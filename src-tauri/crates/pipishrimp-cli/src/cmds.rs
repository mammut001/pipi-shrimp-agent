//! Small non-interactive subcommands: `config show`, `logout`, `doctor`.
//! Everything takes its dependencies (config path, secret store, env, io) as
//! parameters so it can be tested without touching the real keychain. No
//! function here ever prints an API key.

use std::io::{BufRead, Write};
use std::path::Path;

use crate::onboarding::config::{self, Config};
use crate::onboarding::providers;
use crate::onboarding::resolve::{find_key, key_read_error, KeySource};
use crate::onboarding::secrets::{account_for, is_no_keychain, SecretStore};
use crate::onboarding::validate::{fetch_models, validate_key};

const OK: &str = "\u{2713}";
const BAD: &str = "\u{2717}";

pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn load_cfg(path: &Path) -> (Option<Config>, Option<String>) {
    match config::load_from(path) {
        Ok(c) => (c, None),
        Err(e) => (None, Some(e.to_string())),
    }
}

/// The resolved provider as one JSON object (camelCase, same shape as the protocol's
/// `ProviderConfig`). Contains the API key: only ever written to a client's stdout.
pub fn provider_export_json(r: &crate::onboarding::resolve::Resolved) -> String {
    serde_json::json!({
        "id": r.provider.id,
        "style": r.provider.style.as_str(),
        "baseUrl": r.base_url,
        "model": r.model,
        "apiKey": r.api_key,
        "name": r.provider.name,
    })
    .to_string()
}

/// `pipishrimp config show`.
pub fn config_show(
    cfg_path: &Path,
    env: EnvLookup,
    store: &dyn SecretStore,
    out: &mut dyn Write,
) -> i32 {
    let (cfg, err) = load_cfg(cfg_path);
    let _ = writeln!(out, "config file: {}", cfg_path.display());
    if let Some(e) = err {
        let _ = writeln!(out, "  could not read it: {e}");
        return 1;
    }
    let Some(cfg) = cfg.filter(|c| c.provider.is_some()) else {
        let _ = writeln!(out, "no provider configured; run `pipishrimp login`");
        let orch = config::load_from(cfg_path)
            .ok()
            .flatten()
            .and_then(|c| c.orchestrator);
        crate::orchestrator::write_block(orch.as_ref(), out);
        return 0;
    };
    let id = cfg.provider.clone().unwrap_or_default();
    let info = providers::find(&id);
    let name = info.map(|p| p.name).unwrap_or("unknown provider");
    let _ = writeln!(out, "provider:    {id} ({name})");
    let model = cfg
        .model
        .clone()
        .or_else(|| info.and_then(|p| p.models.first().map(|m| m.to_string())))
        .unwrap_or_else(|| "(none)".into());
    let _ = writeln!(out, "model:       {model}");
    let _ = writeln!(
        out,
        "effort:      {}",
        cfg.effort.as_deref().unwrap_or("(model default)")
    );
    let (url, how) = match (&cfg.base_url, info) {
        (Some(u), _) => (u.clone(), "custom"),
        (None, Some(p)) if !p.base_url.is_empty() => (p.base_url.to_string(), "default"),
        _ => ("(not set)".into(), ""),
    };
    let _ = writeln!(
        out,
        "base_url:    {url}{}",
        if how.is_empty() {
            String::new()
        } else {
            format!(" ({how})")
        }
    );
    let saved = store.get(&account_for(&id));
    let env_note = info
        .and_then(|p| {
            env(p.env_var).filter(|k| !k.is_empty()).map(|_| {
                let var = p.env_var;
                match &saved {
                    _ if !p.needs_base_url() => format!("; ${var} is set and takes precedence"),
                    Ok(Some(k)) if !k.is_empty() => {
                        format!("; ${var} is set, but the saved key is used")
                    }
                    Ok(_) => format!("; ${var} is set and is used"),
                    Err(e) if is_no_keychain(e) => format!("; ${var} is set and is used"),
                    Err(_) => format!(
                        "; ${var} is set, but is not used while the saved key cannot be read"
                    ),
                }
            })
        })
        .unwrap_or_default();
    let key = match saved {
        Ok(Some(_)) => match store.file_location(&account_for(&id)) {
            Some(p) => format!("stored in {} (no OS keychain available)", p.display()),
            None => "stored (OS keychain)".to_string(),
        },
        Ok(None) => "not stored".to_string(),
        Err(e) => format!("unknown ({e})"),
    };
    let _ = writeln!(out, "api key:     {key}{env_note}");
    crate::orchestrator::write_block(cfg.orchestrator.as_ref(), out);
    0
}

/// `pipishrimp config set orchestrator on|off`. Switching on with the `anthropic` provider and no
/// default worker model asks the live model list for a cheap one (see `suggest_worker_model`).
pub async fn config_set_orchestrator(
    cfg_path: &Path,
    env: EnvLookup<'_>,
    store: &dyn SecretStore,
    on: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (cfg, perr) = load_cfg(cfg_path);
    if let Some(e) = perr {
        let _ = writeln!(err, "error: cannot read {}: {e}", cfg_path.display());
        return 1;
    }
    let mut cfg = cfg.unwrap_or_default();
    let mut o = cfg.orchestrator.clone().unwrap_or_default();
    let was = o.enabled;
    o.enabled = on;
    let mut suggested = None;
    if on && o.default_worker_model.is_none() {
        if let Some(info) = cfg
            .provider
            .as_deref()
            .and_then(providers::find)
            .filter(|p| p.id == "anthropic")
        {
            let url = effective_url(Some(&cfg), info);
            match live_models(info, &url, env, store).await {
                Ok(list) => {
                    suggested = crate::orchestrator::apply_suggestion(&mut o, info.id, &list)
                }
                Err(why) => {
                    let _ = writeln!(err, "note: could not fetch the live model list ({why}); workers will use the orchestrator model");
                }
            }
        }
    }
    cfg.orchestrator = Some(o);
    if let Err(e) = config::save_to(cfg_path, &cfg) {
        let _ = writeln!(err, "error: could not save config: {e}");
        return 1;
    }
    let state = |b: bool| if b { "on" } else { "off" };
    let _ = writeln!(out, "orchestrator: {} -> {}", state(was), state(on));
    if let Some(m) = suggested {
        let _ = writeln!(out, "default worker model: {m} (suggested; change with `config set worker-model default <id>`)");
    }
    0
}

/// `pipishrimp config set worker-model <role|default> <model>`.
pub fn config_set_worker_model(
    cfg_path: &Path,
    role: &str,
    model: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (cfg, perr) = load_cfg(cfg_path);
    if let Some(e) = perr {
        let _ = writeln!(err, "error: cannot read {}: {e}", cfg_path.display());
        return 1;
    }
    let mut cfg = cfg.unwrap_or_default();
    let mut o = cfg.orchestrator.clone().unwrap_or_default();
    if let Err(e) = crate::orchestrator::set_worker_model(&mut o, role, model) {
        let _ = writeln!(err, "error: {e}");
        return 2;
    }
    cfg.orchestrator = Some(o);
    if let Err(e) = config::save_to(cfg_path, &cfg) {
        let _ = writeln!(err, "error: could not save config: {e}");
        return 1;
    }
    let _ = writeln!(
        out,
        "worker model for {}: {}",
        role.trim().to_lowercase(),
        model.trim()
    );
    0
}

/// `pipishrimp logout [--provider id] [--yes]`.
pub fn logout(
    store: &dyn SecretStore,
    cfg_path: &Path,
    provider: Option<&str>,
    yes: bool,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> i32 {
    let (cfg, load_error) = load_cfg(cfg_path);
    let load_error = load_error.map(|e| format!("cannot read {}: {e}", cfg_path.display()));
    if let (None, Some(e)) = (provider, &load_error) {
        let _ = writeln!(out, "error: {e}");
        return 1;
    }
    let Some(id) = provider
        .map(String::from)
        .or_else(|| cfg.as_ref().and_then(|c| c.provider.clone()))
    else {
        let _ = writeln!(
            out,
            "nothing to log out of: no provider configured (pass --provider <id>)"
        );
        return 1;
    };
    let Some(info) = providers::find(&id) else {
        let _ = writeln!(out, "error: unknown provider '{id}'");
        return 2;
    };
    if !yes {
        let _ = write!(
            out,
            "Remove the saved API key for {} and its config entry? [y/N] ",
            info.name
        );
        let _ = out.flush();
        let mut line = String::new();
        let _ = input.read_line(&mut line);
        if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
            let _ = writeln!(out, "aborted; nothing changed");
            return 1;
        }
    }
    if let Err(e) = store.delete(&account_for(info.id)) {
        let _ = writeln!(out, "error: {e}");
        return 1;
    }
    let _ = writeln!(out, "{OK} removed the saved API key for {}", info.name);
    if let Some(e) = &load_error {
        let _ = writeln!(out, "the config entry could not be checked: {e}");
    }
    if cfg.as_ref().and_then(|c| c.provider.as_deref()) == Some(info.id) {
        match config::save_to(
            cfg_path,
            &Config {
                orchestrator: crate::orchestrator::for_new_provider(
                    cfg.as_ref().and_then(|c| c.orchestrator.clone()),
                ),
                plugins: cfg.as_ref().and_then(|c| c.plugins.clone()),
                // Settings that have nothing to do with the provider stay.
                mouse: cfg.as_ref().is_some_and(|c| c.mouse),
                effort: cfg.as_ref().and_then(|c| c.effort.clone()),
                ..Default::default()
            },
        ) {
            Ok(()) => {
                let _ = writeln!(
                    out,
                    "{OK} cleared the config entry ({})",
                    cfg_path.display()
                );
            }
            Err(e) => {
                let _ = writeln!(out, "error: could not update config: {e}");
                return 1;
            }
        }
    }
    let _ = writeln!(out, "run `pipishrimp login` to set up a provider again");
    0
}

/// API key for `info`, in the order of [`find_key`]. Err = readable reason
/// (e.g. keychain timeout); Ok(None) = no key anywhere.
fn lookup_key(
    info: &'static providers::ProviderInfo,
    env: EnvLookup,
    store: &dyn SecretStore,
) -> Result<Option<String>, String> {
    match find_key(info, env, store) {
        Ok(v) => Ok(v.map(|(k, _)| k)),
        Err(e) => Err(key_read_error(info, &e)),
    }
}

fn effective_url(cfg: Option<&Config>, info: &providers::ProviderInfo) -> String {
    cfg.filter(|c| c.provider.as_deref() == Some(info.id))
        .and_then(|c| c.base_url.clone())
        .unwrap_or_else(|| info.base_url.to_string())
}

/// Live model list for `info`, or a readable reason why it is unavailable.
async fn live_models(
    info: &'static providers::ProviderInfo,
    url: &str,
    env: EnvLookup<'_>,
    store: &dyn SecretStore,
) -> Result<Vec<String>, String> {
    if url.is_empty() {
        return Err("no base URL configured".into());
    }
    match lookup_key(info, env, store)? {
        Some(k) => fetch_models(info.style, url, &k).await,
        None => Err(format!(
            "no API key (run `pipishrimp login` or set {})",
            info.env_var
        )),
    }
}

/// `pipishrimp models [--provider id]`: stdout = one id per line (newest first),
/// `*` marks the configured model; notes go to `err`.
pub async fn models(
    cfg_path: &Path,
    env: EnvLookup<'_>,
    store: &dyn SecretStore,
    provider: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let (cfg, perr) = load_cfg(cfg_path);
    if let Some(e) = perr {
        let _ = writeln!(err, "error: cannot read {}: {e}", cfg_path.display());
        return 1;
    }
    let Some(id) = provider
        .map(String::from)
        .or_else(|| cfg.as_ref().and_then(|c| c.provider.clone()))
    else {
        let _ = writeln!(
            err,
            "error: no provider configured; run `pipishrimp login` (or pass --provider <id>)"
        );
        return 2;
    };
    let Some(info) = providers::find(&id) else {
        let _ = writeln!(err, "error: unknown provider '{id}'");
        return 2;
    };
    let current = cfg
        .as_ref()
        .filter(|c| c.provider.as_deref() == Some(info.id))
        .and_then(|c| c.model.clone());
    let url = effective_url(cfg.as_ref(), info);
    let list = match live_models(info, &url, env, store).await {
        Ok(l) => l,
        Err(why) => {
            let _ = writeln!(
                err,
                "note: could not fetch the live model list ({why}); showing built-in suggestions"
            );
            info.models.iter().map(|m| m.to_string()).collect()
        }
    };
    for m in &list {
        let mark = if current.as_deref() == Some(m.as_str()) {
            "*"
        } else {
            " "
        };
        let _ = writeln!(out, "{mark} {m}");
    }
    if let Some(cur) = current.filter(|c| !list.contains(c)) {
        let _ = writeln!(err, "note: the model \"{cur}\" is not in this list");
    }
    0
}

/// `pipishrimp config set model <id>`.
pub async fn config_set_model(
    cfg_path: &Path,
    env: EnvLookup<'_>,
    store: &dyn SecretStore,
    id: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let id = id.trim();
    if id.is_empty() {
        let _ = writeln!(err, "error: model id must not be empty");
        return 2;
    }
    let (cfg, perr) = load_cfg(cfg_path);
    if let Some(e) = perr {
        let _ = writeln!(err, "error: cannot read {}: {e}", cfg_path.display());
        return 1;
    }
    let Some(mut cfg) = cfg.filter(|c| c.provider.is_some()) else {
        let _ = writeln!(err, "error: no provider configured; run `pipishrimp login` or `pipishrimp config set provider <id>` first");
        return 1;
    };
    let info = cfg.provider.as_deref().and_then(providers::find);
    if let Some(info) = info {
        let url = effective_url(Some(&cfg), info);
        match live_models(info, &url, env, store).await {
            Ok(l) if !l.iter().any(|m| m == id) => {
                let _ = writeln!(err, "warning: \"{id}\" is not in the provider's live model list (run `pipishrimp models`); saving anyway");
            }
            Ok(_) => {}
            Err(why) => {
                let _ = writeln!(err, "warning: could not verify the model against the live list ({why}); saving anyway");
            }
        }
    }
    let old = cfg.model.clone().unwrap_or_else(|| "(default)".into());
    cfg.model = Some(id.to_string());
    if let Err(e) = config::save_to(cfg_path, &cfg) {
        let _ = writeln!(err, "error: could not save config: {e}");
        return 1;
    }
    let _ = writeln!(out, "model: {old} -> {id}");
    0
}

/// `pipishrimp config set provider <id>`. The saved model and base URL belong to
/// the old provider, so they are reset when the provider actually changes.
pub fn config_set_provider(
    cfg_path: &Path,
    id: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(info) = providers::find(id.trim()) else {
        let ids: Vec<&str> = providers::PROVIDERS.iter().map(|p| p.id).collect();
        let _ = writeln!(
            err,
            "error: unknown provider '{id}'; choose one of: {}",
            ids.join(", ")
        );
        return 2;
    };
    let (cfg, perr) = load_cfg(cfg_path);
    if let Some(e) = perr {
        let _ = writeln!(err, "error: cannot read {}: {e}", cfg_path.display());
        return 1;
    }
    let cfg = cfg.unwrap_or_default();
    let old = cfg.provider.clone().unwrap_or_else(|| "(none)".into());
    let new_cfg = if cfg.provider.as_deref() == Some(info.id) {
        cfg
    } else {
        // The model and base URL belong to the old provider; settings that do not stay.
        Config {
            provider: Some(info.id.into()),
            orchestrator: crate::orchestrator::for_new_provider(cfg.orchestrator.clone()),
            plugins: cfg.plugins.clone(),
            mouse: cfg.mouse,
            effort: cfg.effort.clone(),
            ..Default::default()
        }
    };
    if let Err(e) = config::save_to(cfg_path, &new_cfg) {
        let _ = writeln!(err, "error: could not save config: {e}");
        return 1;
    }
    let _ = writeln!(out, "provider: {old} -> {}", info.id);
    if old != info.id {
        let _ = writeln!(out, "model and base URL reset; run `pipishrimp models` and `pipishrimp config set model <id>`");
        let _ = writeln!(
            out,
            "if no key is saved for {}, run `pipishrimp login --provider {}`",
            info.name, info.id
        );
    }
    0
}

struct Check<'a> {
    out: &'a mut dyn Write,
    failed: bool,
}

impl Check<'_> {
    fn pass(&mut self, what: &str, detail: &str) {
        let _ = writeln!(self.out, "  {OK} {what:<20} {detail}");
    }
    fn fail(&mut self, what: &str, detail: &str, fix: &str) {
        self.failed = true;
        let _ = writeln!(self.out, "  {BAD} {what:<20} {detail}");
        let _ = writeln!(self.out, "      fix: {fix}");
    }
    /// Reported, but does not fail the run.
    fn warn(&mut self, what: &str, detail: &str, fix: &str) {
        let _ = writeln!(self.out, "  ! {what:<20} {detail}");
        let _ = writeln!(self.out, "      fix: {fix}");
    }
    fn skip(&mut self, what: &str, why: &str) {
        let _ = writeln!(self.out, "  - {what:<20} skipped ({why})");
    }
}

/// Optional programs some features shell out to: reported, never a failure.
fn doctor_tools(c: &mut Check<'_>) {
    let have = |prog: &str, arg: &str| std::process::Command::new(prog).arg(arg).output().is_ok();
    if have("git", "--version") {
        c.pass("git", "found (needed by `pipishrimp research`)");
    } else {
        c.warn(
            "git",
            "not found",
            "install git to use `pipishrimp research`",
        );
    }
    c.pass(
        "updates",
        &crate::update_check::status(env!("CARGO_PKG_VERSION")),
    );
    if have("rg", "--version") {
        c.pass("ripgrep", "found (fast, .gitignore-aware code search)");
    } else {
        c.warn(
            "ripgrep",
            "not found (code search falls back to grep: slower, ignores .gitignore)",
            "brew install ripgrep (or apt install ripgrep)",
        );
    }
    if have("pdftotext", "-v") {
        c.pass("pdf reading", "pdftotext found");
    } else {
        c.warn(
            "pdf reading",
            "pdftotext not found (the pdf_read tool needs it)",
            "brew install poppler (or apt install poppler-utils)",
        );
    }
}

fn doctor_plugins(c: &mut Check<'_>, paths: &pipishrimp_plugins::Paths) {
    use crate::plugin_cmds::{reserved_commands, CLI_VERSION};
    use pipishrimp_plugins::{inspect_all, LoadOptions, PluginRegistry};
    let list = match inspect_all(paths, CLI_VERSION) {
        Ok(l) => l,
        Err(e) => {
            c.fail(
                "plugins",
                &format!("{e:#}"),
                "fix or delete the plugins state file; installed plugins stay on disk",
            );
            return;
        }
    };
    if list.is_empty() {
        c.skip("plugins", "none installed");
    } else {
        doctor_installed_plugins(c, &list);
    }
    // Command files are loaded (and can be skipped) without any installed plugin.
    let mut o = LoadOptions::new(CLI_VERSION, reserved_commands());
    o.paths = Some(paths.clone());
    let reg = PluginRegistry::load(o);
    for (name, forms) in reg.ambiguous_commands() {
        c.warn(
            "ambiguous command",
            &format!("/{name} is defined by {}", forms.join(" and ")),
            &format!(
                "use the qualified form ({}) or disable one plugin",
                forms.join(" / ")
            ),
        );
    }
    // Plugins with a problem were reported above.
    let reported: Vec<String> = list
        .iter()
        .filter(|s| s.problem.is_some())
        .map(|s| format!("plugin {} {} skipped:", s.name, s.version))
        .collect();
    for w in reg.warnings() {
        if reported.iter().any(|r| w.starts_with(r)) {
            continue;
        }
        if w.contains("shadow") {
            c.fail(
                "reserved command",
                w,
                "the command was skipped; rename it (or ask the plugin's author to)",
            );
        } else {
            c.warn("plugin warning", w, "fix or remove what it names");
        }
    }
}

fn doctor_installed_plugins(c: &mut Check<'_>, list: &[pipishrimp_plugins::PluginStatus]) {
    use pipishrimp_plugins::ProblemKind;
    let enabled = list.iter().filter(|s| s.enabled).count();
    c.pass(
        "plugins",
        &format!("{} installed, {enabled} enabled", list.len()),
    );
    for s in list {
        let Some(p) = &s.problem else { continue };
        let (label, fix) = match p.kind {
            ProblemKind::Invalid => ("manifest invalid", "fix plugin.toml and reinstall with --force, or `pipishrimp plugin remove`"),
            ProblemKind::Checksum => ("checksum mismatch", "files changed after install: reinstall with --force, or `pipishrimp plugin remove`"),
            ProblemKind::Compat => ("not compatible", "upgrade pipishrimp or install a compatible plugin version"),
            ProblemKind::Missing => ("package missing", "reinstall the plugin or `pipishrimp plugin remove`"),
        };
        c.fail(
            label,
            &format!("{} {}: {}", s.name, s.version, p.message),
            fix,
        );
    }
    doctor_mcp(c, list);
    doctor_providers(c, list);
}

/// Signature policy, trusted keys and installed registry plugins without a verified signature.
/// A warning, except that under `required` such a plugin is a failure.
fn doctor_signatures(
    c: &mut Check<'_>,
    paths: &pipishrimp_plugins::Paths,
    cfg: Option<&Config>,
    env: EnvLookup<'_>,
) {
    use crate::plugin_cmds::CLI_VERSION;
    use pipishrimp_plugins::{inspect_all, SignaturePolicy};
    let env_v = env(crate::plugin_trust::ENV_SIGNATURES);
    let sc = match crate::plugin_trust::resolve(
        cfg.and_then(|c| c.plugins.as_ref()),
        env_v.as_deref(),
    ) {
        Ok(s) => s,
        Err(e) => {
            c.fail(
                "plugin signatures",
                &e,
                "fix `[plugins]` in config.toml or PIPISHRIMP_PLUGIN_SIGNATURES",
            );
            return;
        }
    };
    let n_keys = sc.store.keys().len();
    let head = format!(
        "policy {}, {n_keys} trusted key(s)",
        crate::plugin_trust::policy_label(sc.policy)
    );
    let list = inspect_all(paths, CLI_VERSION).unwrap_or_default();
    let lock = pipishrimp_plugins::state::load_lock(paths).unwrap_or_default();
    let unverified: Vec<String> = list
        .iter()
        .filter(|s| !s.linked && s.source.starts_with("registry:"))
        .filter(|s| {
            lock.find(&s.name, &s.version)
                .and_then(|e| e.verified_by.as_ref())
                .is_none()
        })
        .map(|s| format!("{} {}", s.name, s.version))
        .collect();
    if unverified.is_empty() {
        c.pass("plugin signatures", &head);
        return;
    }
    let detail = format!(
        "{head}; installed without a verified signature: {}",
        unverified.join(", ")
    );
    if sc.policy == SignaturePolicy::Required {
        c.fail(
            "plugin signatures",
            &detail,
            "remove and reinstall them from a signed package, or relax `[plugins] signatures`",
        );
    } else {
        c.warn(
            "plugin signatures",
            &detail,
            "trust the publisher's key with `pipishrimp plugin trust add`, then reinstall; or accept the risk",
        );
    }
}

/// MCP servers of installed plugins: command resolvable, package file present and executable.
fn doctor_mcp(c: &mut Check<'_>, list: &[pipishrimp_plugins::PluginStatus]) {
    use crate::plugin_mcp_cmds::{check_servers, Level};
    let path = std::env::var_os("PATH");
    for f in check_servers(list, path.as_deref()) {
        match f.level {
            Level::Pass => c.pass(&f.label, &f.detail),
            Level::Warn => c.warn(&f.label, &f.detail, &f.fix),
            Level::Fail => c.fail(&f.label, &f.detail, &f.fix),
        }
    }
}

/// Tool providers of installed plugins: command resolvable for this platform, never started.
fn doctor_providers(c: &mut Check<'_>, list: &[pipishrimp_plugins::PluginStatus]) {
    use crate::plugin_mcp_cmds::{check_providers, Level};
    let path = std::env::var_os("PATH");
    for f in check_providers(list, path.as_deref()) {
        match f.level {
            Level::Pass => c.pass(&f.label, &f.detail),
            Level::Warn => c.warn(&f.label, &f.detail, &f.fix),
            Level::Fail => c.fail(&f.label, &f.detail, &f.fix),
        }
    }
}

/// `pipishrimp context`: list discovered project context files (no model call).
pub fn context(loader: &crate::session::ContextLoader, prompt: bool, out: &mut dyn Write) -> i32 {
    if prompt {
        if let Some(p) = loader.system_prompt() {
            let _ = write!(out, "{p}");
        }
        return 0;
    }
    let _ = writeln!(out, "{}", loader.describe());
    0
}

/// `plugin commands`: `[{name, plugin, description, argumentHint}]`, `name` as it must be typed.
pub fn plugin_commands(loader: &crate::session::ContextLoader, out: &mut dyn Write) -> i32 {
    let mut list: Vec<serde_json::Value> = loader
        .plugins()
        .commands()
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": if c.ambiguous { &c.qualified_name } else { &c.name },
                "plugin": c.plugin,
                "description": c.description,
                "argumentHint": c.argument_hint,
            })
        })
        .collect();
    // Commands of published plugins that are not installed: sending one offers the install.
    let taken: std::collections::HashSet<String> = loader
        .plugins()
        .commands()
        .iter()
        .map(|c| c.name.clone())
        .collect();
    for (plugin, name, description) in crate::plugin_cmds::installable_commands() {
        if !taken.contains(&name) {
            list.push(serde_json::json!({
                "name": name,
                "plugin": plugin,
                "description": crate::plugin_cmds::installable_description(&plugin, &description),
                "argumentHint": null,
                "installed": false,
            }));
        }
    }
    let _ = writeln!(out, "{}", serde_json::Value::Array(list));
    0
}

/// `plugin expand <input>`: `{prompt, notice}` for a plugin command, exit 1 for anything else
/// (with `{hint, plugin}` when an uninstalled plugin provides the command).
pub fn plugin_expand(
    loader: &crate::session::ContextLoader,
    input: &str,
    out: &mut dyn Write,
) -> i32 {
    match loader.plugins().expand_command(input) {
        Some(x) => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::json!({"prompt": x.prompt, "notice": x.notice})
            );
            0
        }
        // Not a command; if an uninstalled plugin provides it, say which (as `run` does), so the
        // desktop can offer to install it like the TUI does.
        None => {
            if let Some((plugin, word)) = crate::plugin_cmds::missing_plugin(input) {
                let hint = pipishrimp_plugins::suggest::headless_hint(&word, &plugin);
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::json!({ "hint": hint, "plugin": plugin })
                );
            }
            1
        }
    }
}

/// Reads the schema version read-only: never creates, migrates or writes.
fn doctor_database(c: &mut Check<'_>, db: &Path) {
    use pipishrimp_engine::database::{latest_schema_version, peek_schema_version};
    let supported = latest_schema_version();
    match peek_schema_version(db) {
        Ok(None) => c.pass("database", &format!("{} is created at first use", db.display())),
        Ok(Some(found)) if found > supported => c.fail(
            "database",
            &format!(
                "{} was written by a newer pipishrimp (schema v{found}; this build supports up to v{supported})",
                db.display()
            ),
            "update pipishrimp (and the desktop app) before using this data directory",
        ),
        Ok(Some(found)) => c.pass(
            "database",
            &format!(
                "{} (schema v{found}; this build supports up to v{supported})",
                db.display()
            ),
        ),
        Err(e) => c.fail(
            "database",
            &format!("{} cannot be read: {e}", db.display()),
            "check the file permissions, or restore a backup from the backups folder",
        ),
    }
}

/// `pipishrimp doctor`. Returns 0 when every check passes, 1 otherwise.
pub async fn doctor(
    cfg_path: &Path,
    env: EnvLookup<'_>,
    store: &dyn SecretStore,
    data_dir: &Path,
    out: &mut dyn Write,
) -> i32 {
    let _ = writeln!(out, "pipishrimp doctor");
    let mut c = Check { out, failed: false };

    // 1. config
    let (cfg, err) = load_cfg(cfg_path);
    let mut cfg_ok = false;
    match (&cfg, err) {
        (_, Some(e)) => c.fail(
            "config file",
            &format!("cannot parse {}: {e}", cfg_path.display()),
            "fix or delete the file, then run `pipishrimp login`",
        ),
        (None, None) => c.fail(
            "config file",
            &format!("not found at {}", cfg_path.display()),
            "run `pipishrimp login`",
        ),
        (Some(cf), None) if cf.provider.is_none() => {
            c.fail("config file", "no provider set", "run `pipishrimp login`")
        }
        (Some(_), None) => {
            cfg_ok = true;
            c.pass("config file", &cfg_path.display().to_string());
        }
    }
    let info = cfg
        .as_ref()
        .and_then(|cf| cf.provider.as_deref())
        .and_then(providers::find);
    if cfg_ok {
        match info {
            Some(p) => {
                let model = cfg
                    .as_ref()
                    .and_then(|cf| cf.model.clone())
                    .or_else(|| p.models.first().map(|m| m.to_string()));
                c.pass(
                    "provider",
                    &format!(
                        "{} / {}",
                        p.name,
                        model.unwrap_or_else(|| "(no model)".into())
                    ),
                );
            }
            None => c.fail(
                "provider",
                "unknown provider id in config",
                "run `pipishrimp login` and pick one from the list",
            ),
        }
    }

    // 2+3. api key. Where an env var wins, the keychain is never read (a read can pop a macOS
    // prompt); with no provider there is nothing to look up.
    let env_key = info.and_then(|p| env(p.env_var)).filter(|k| !k.is_empty());
    let mut key = None;
    if let Some(p) = info {
        let from_env = format!("from ${}", p.env_var);
        if env_key.is_some() && !p.needs_base_url() {
            key = env_key;
            c.skip(
                "keychain access",
                "not needed, the key comes from the environment",
            );
            c.pass("api key", &from_env);
        } else {
            let none_fix = format!("run `pipishrimp login` or export {}", p.env_var);
            match find_key(p, env, store) {
                Ok(Some((k, KeySource::Env))) => {
                    key = Some(k);
                    c.skip("keychain access", "no saved key");
                    c.pass("api key", &from_env);
                }
                Ok(Some((k, KeySource::Store))) => {
                    key = Some(k);
                    match store.file_location(&account_for(p.id)) {
                        // The keychain may have failed: do not call it readable.
                        Some(f) => {
                            c.skip("keychain access", "not used, the key is in secrets.toml");
                            c.pass(
                                "api key",
                                &format!("saved in {} (no OS keychain available)", f.display()),
                            );
                        }
                        None => {
                            c.pass("keychain access", "readable");
                            c.pass("api key", "saved in the OS keychain");
                        }
                    }
                }
                Ok(None) => {
                    let saved = store.get(&account_for(p.id));
                    if saved.is_err_and(|e| is_no_keychain(&e)) {
                        c.skip(
                            "keychain access",
                            "no OS keychain; keys are kept in secrets.toml",
                        );
                        c.fail("api key", "none found", "run `pipishrimp login`");
                    } else {
                        c.pass("keychain access", "readable");
                        c.fail("api key", "none found", &none_fix);
                    }
                }
                Err(e) => {
                    let e = key_read_error(p, &e);
                    let fix = if p.needs_base_url() {
                        "unlock the OS keychain / allow access, or run `pipishrimp login`"
                    } else {
                        "unlock the OS keychain / allow access, or set the provider's API key env var instead"
                    };
                    c.fail("keychain access", &e, fix);
                    // The variable does not reach a custom endpoint now.
                    let key_fix = if p.needs_base_url() {
                        "run `pipishrimp login`"
                    } else {
                        &none_fix
                    };
                    c.fail("api key", "could not be read", key_fix);
                }
            }
        }
    } else {
        c.skip("keychain access", "no provider");
        match crate::onboarding::resolve::env_key_hint(env) {
            Some(h) => c.skip(
                "api key",
                &format!("no provider; {}", h.replace('\n', "; ")),
            ),
            None => c.skip("api key", "no provider"),
        }
    }

    // 4. reachability
    match (info, key) {
        (Some(p), Some(k)) => {
            let url = cfg
                .as_ref()
                .and_then(|cf| cf.base_url.clone())
                .unwrap_or_else(|| p.base_url.to_string());
            if url.is_empty() {
                c.fail(
                    "provider reachable",
                    "no base URL configured",
                    "run `pipishrimp login` and enter the endpoint URL",
                );
            } else {
                match validate_key(p.style, &url, &k).await {
                    Ok(()) => {
                        c.pass(
                            "provider reachable",
                            &format!("the model list at {url} answered OK"),
                        );
                        let configured = cfg.as_ref().and_then(|cf| cf.model.clone());
                        match (configured, fetch_models(p.style, &url, &k).await) {
                            (Some(m), Ok(list)) if list.contains(&m) => {
                                c.pass("configured model", &format!("{m} is available"))
                            }
                            (Some(m), Ok(_)) => c.fail(
                                "configured model",
                                &format!("{m} is not in the provider's live model list (retired or misspelled)"),
                                "run `pipishrimp models`, then `pipishrimp config set model <id>`",
                            ),
                            _ => c.skip("configured model", "live model list unavailable"),
                        }
                    }
                    Err(e) => {
                        let fix = if e.contains("rejected") {
                            "the key was refused; run `pipishrimp login` with a valid key"
                        } else if e.contains("network") {
                            "check your network/proxy and the base URL"
                        } else {
                            "check the base URL and the provider's status page"
                        };
                        c.fail("provider reachable", &e, fix);
                    }
                }
            }
        }
        _ => c.skip("provider reachable", "needs a provider and a key"),
    }

    // 5. database dir
    let probe = data_dir.join(".pipishrimp-doctor-probe");
    match std::fs::create_dir_all(data_dir).and_then(|_| std::fs::write(&probe, b"ok")) {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            c.pass(
                "database location",
                &format!("{} is writable", data_dir.display()),
            );
            doctor_database(&mut c, &data_dir.join("data.db"));
        }
        Err(e) => c.fail(
            "database location",
            &format!("{} is not writable: {e}", data_dir.display()),
            "fix the directory permissions or set PIPI_SHRIMP_DATA_DIR to a writable folder",
        ),
    }

    // 6. plugins
    let plugin_paths = pipishrimp_plugins::Paths {
        config_dir: cfg_path.parent().map(Path::to_path_buf).unwrap_or_default(),
        data_dir: data_dir.to_path_buf(),
    };
    doctor_plugins(&mut c, &plugin_paths);
    doctor_signatures(&mut c, &plugin_paths, cfg.as_ref(), env);
    doctor_tools(&mut c);

    let failed = c.failed;
    let _ = writeln!(
        c.out,
        "{}",
        if failed {
            "some checks failed"
        } else {
            "all checks passed"
        }
    );
    if failed {
        1
    } else {
        0
    }
}

/// `pipishrimp pricing status`: which price table the cost estimates use.
pub fn pricing_status<W: Write>(w: &mut W, path: &Path) -> i32 {
    use pipishrimp_engine::pricing::{bundled_is_newer, effective_pricing_table, PricingTable};
    let saved = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<PricingTable>(&text).ok())
        .filter(|table| !table.models.is_empty());
    let (what, from) = match &saved {
        Some(t) if bundled_is_newer(t) => (
            "bundled snapshot",
            format!(
                "built into this version, newer than the saved table of {} at {}",
                t.meta.updated_at,
                path.display()
            ),
        ),
        Some(_) => ("saved table", path.display().to_string()),
        None => ("bundled snapshot", "built into this version".to_string()),
    };
    let table = effective_pricing_table(path);
    let _ = writeln!(w, "price table: {what} ({from})");
    let _ = writeln!(
        w,
        "  updated {} \u{b7} {} models ({} active)",
        table.meta.updated_at, table.meta.count, table.meta.active_count
    );
    if what == "bundled snapshot" {
        let _ = writeln!(w, "  refresh it with: pipishrimp pricing update");
    }
    0
}

/// `pipishrimp pricing update`: fetch the public OpenRouter catalog and save it as the price table.
/// The previous table is kept when anything fails.
pub async fn pricing_update<W: Write, E: Write>(w: &mut W, e: &mut E) -> i32 {
    match pipishrimp_engine::pricing::refresh_pricing_table().await {
        Ok(t) => {
            let _ = writeln!(
                w,
                "{OK} price table updated: {} models ({} active), saved to {}",
                t.meta.count,
                t.meta.active_count,
                pipishrimp_engine::pricing::pricing_file_path().display()
            );
            0
        }
        Err(err) => {
            let _ = writeln!(e, "error: {err}\n  the previous price table is kept");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_export_is_camel_case_json_with_the_key() {
        use crate::onboarding::{providers, resolve::Resolved};
        let r = Resolved {
            provider: providers::find("anthropic").unwrap(),
            base_url: "https://api.anthropic.com/v1".into(),
            model: "claude-x".into(),
            api_key: "sk-secret".into(),
        };
        let v: serde_json::Value = serde_json::from_str(&provider_export_json(&r)).unwrap();
        assert_eq!(v["id"], "anthropic");
        assert_eq!(v["style"], "anthropic");
        assert_eq!(v["baseUrl"], "https://api.anthropic.com/v1");
        assert_eq!(v["model"], "claude-x");
        assert_eq!(v["apiKey"], "sk-secret");
        assert_eq!(v["name"], "Anthropic");
    }

    use super::*;
    use crate::onboarding::secrets::MemorySecretStore;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn pricing_status_says_when_the_built_in_table_is_newer() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("model_pricing.json");
        let mut t = pipishrimp_engine::pricing::bundled_snapshot();
        t.meta.updated_at = "2000-01-01 00:00:00+0000".into();
        pipishrimp_engine::pricing::save_pricing_table_to(&path, &t).unwrap();
        let mut out = Vec::new();
        assert_eq!(pricing_status(&mut out, &path), 0);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("newer than the saved table of 2000-01-01"),
            "{out}"
        );
        assert!(out.contains("pricing update"), "{out}");
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn setup(provider: &str, url: Option<&str>) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        config::save_to(
            &p,
            &Config {
                provider: Some(provider.into()),
                base_url: url.map(String::from),
                model: Some("m1".into()),
                effort: None,
                mouse: false,
                orchestrator: None,
                plugins: None,
            },
        )
        .unwrap();
        (d, p)
    }

    #[test]
    fn doctor_plugins_reports_counts_tamper_and_ambiguity() {
        use pipishrimp_plugins::{install, Consent, InstallOptions, Paths};
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let run = |paths: &Paths| {
            let mut out = Vec::new();
            let failed = {
                let mut c = Check {
                    out: &mut out,
                    failed: false,
                };
                doctor_plugins(&mut c, paths);
                c.failed
            };
            (failed, String::from_utf8(out).unwrap())
        };
        let (failed, s) = run(&paths);
        assert!(!failed && s.contains("none installed"), "{s}");

        let mk = |name: &str| {
            let d = t.path().join(format!("src-{name}"));
            std::fs::create_dir_all(d.join("commands")).unwrap();
            std::fs::write(d.join("commands/dup.md"), "x").unwrap();
            std::fs::write(
                d.join("plugin.toml"),
                format!("[plugin]\nname = \"{name}\"\nversion = \"1.0.0\"\n[[commands]]\nname = \"dup\"\nfile = \"commands/dup.md\"\n"),
            )
            .unwrap();
            let o = InstallOptions {
                link: false,
                force: false,
                cli_version: crate::plugin_cmds::CLI_VERSION.into(),
                reserved_commands: vec![],
                consent: Consent::Yes,
                extra: Default::default(),
            };
            install(&paths, &d, o, &mut Vec::new()).unwrap().unwrap();
        };
        mk("aaa");
        mk("bbb");
        let (failed, s) = run(&paths);
        assert!(!failed, "ambiguity only warns: {s}");
        assert!(
            s.contains("2 installed, 2 enabled")
                && s.contains("ambiguous command")
                && s.contains("aaa:dup"),
            "{s}"
        );

        std::fs::write(
            paths.version_dir("bbb", "1.0.0").join("commands/dup.md"),
            "tampered",
        )
        .unwrap();
        let (failed, s) = run(&paths);
        assert!(failed && s.contains("checksum mismatch"), "{s}");
    }

    #[test]
    fn plugin_commands_and_expand_for_gui_clients() {
        use pipishrimp_plugins::{install, Consent, InstallOptions, LoadOptions, Paths};
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let o = InstallOptions {
            link: false,
            force: false,
            cli_version: "0.0.6".into(),
            reserved_commands: vec![],
            consent: Consent::Yes,
            extra: Default::default(),
        };
        install(&paths, &fixture, o, &mut Vec::new())
            .unwrap()
            .unwrap();
        let mut lo = LoadOptions::new("0.0.6", vec![]);
        lo.paths = Some(paths);
        lo.workdir = Some("/w".into());
        let mut l = crate::session::ContextLoader::default();
        l.set_plugins(pipishrimp_plugins::PluginRegistry::load(lo));

        let mut out = Vec::new();
        assert_eq!(plugin_commands(&l, &mut out), 0);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v[0]["name"], "review");
        assert_eq!(v[0]["plugin"], "docs-skills");

        let mut out = Vec::new();
        assert_eq!(plugin_expand(&l, "/review the auth module", &mut out), 0);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(
            v["prompt"].as_str().unwrap().contains("the auth module"),
            "{v}"
        );
        assert!(v["notice"].as_str().unwrap().contains("docs-skills"));

        let mut out = Vec::new();
        assert_eq!(plugin_expand(&l, "/nope x", &mut out), 1);
        assert_eq!(plugin_expand(&l, "plain text", &mut out), 1);
        assert!(out.is_empty());
    }

    #[test]
    fn context_cmd_reports_disabled_empty_and_files() {
        use pipishrimp_runtime::context_files::{DiscoverOptions, Limits};
        let mut out = Vec::new();
        assert_eq!(
            context(&crate::session::ContextLoader::default(), false, &mut out),
            0
        );
        assert!(String::from_utf8(out).unwrap().contains("disabled"));

        let t = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(t.path()).unwrap().join("p");
        std::fs::create_dir_all(&cwd).unwrap();
        let mk = |cwd: &std::path::Path| {
            crate::session::ContextLoader::with_options(DiscoverOptions {
                cwd: cwd.to_path_buf(),
                home: Some(cwd.to_path_buf()),
                global_file: None,
                limits: Limits::default(),
            })
        };
        let mut out = Vec::new();
        context(&mk(&cwd), false, &mut out);
        assert!(String::from_utf8(out).unwrap().contains("no context files"));
        let mut out = Vec::new();
        context(&mk(&cwd), true, &mut out);
        assert!(out.is_empty(), "no prompt without context files");
        std::fs::write(cwd.join("AGENTS.md"), "hi").unwrap();
        let l = mk(&cwd);
        let mut out = Vec::new();
        context(&l, false, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "context: ./AGENTS.md (2 B)\n"
        );
        let mut out = Vec::new();
        context(&l, true, &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), l.system_prompt().unwrap());
        assert!(l
            .system_prompt()
            .unwrap()
            .contains("<project-context path=\"./AGENTS.md\">\nhi\n"));
        assert!(crate::session::ContextLoader::default()
            .system_prompt()
            .is_none());
    }

    #[test]
    fn show_never_prints_key() {
        let (_d, p) = setup("anthropic", None);
        let store = MemorySecretStore::default();
        store
            .set(&account_for("anthropic"), "sk-ant-TOPSECRET9999")
            .unwrap();
        let mut out = Vec::new();
        assert_eq!(config_show(&p, &no_env, &store, &mut out), 0);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("provider:    anthropic (Anthropic)"), "{s}");
        assert!(s.contains("model:       m1"));
        assert!(s.contains("effort:      (model default)"), "{s}");
        assert!(s.contains("https://api.anthropic.com/v1 (default)"));
        assert!(s.contains("api key:     stored"));
        assert!(!s.contains("TOPSECRET") && !s.contains("9999"));
        let mut out = Vec::new();
        config_show(&p, &no_env, &MemorySecretStore::default(), &mut out);
        assert!(String::from_utf8(out).unwrap().contains("not stored"));
    }

    #[tokio::test]
    async fn a_custom_endpoint_is_sent_the_saved_key_not_the_env_key() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer sk-proxy",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":[{"id":"m1"}]})),
            )
            .mount(&s)
            .await;
        let (d, p) = setup("openai-compatible", Some(&format!("{}/v1", s.uri())));
        let store = MemorySecretStore::default();
        store
            .set(&account_for("openai-compatible"), "sk-proxy")
            .unwrap();
        let env = |k: &str| (k == "OPENAI_API_KEY").then(|| "sk-official".to_string());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        models(&p, &env, &store, None, &mut out, &mut err).await;
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        let mut out = Vec::new();
        let code = doctor(&p, &env, &store, &d.path().join("data"), &mut out).await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&out));
        let mut out = Vec::new();
        config_show(&p, &env, &store, &mut out);
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("the saved key is used"), "{t}");
        assert!(!t.contains("takes precedence"), "{t}");
    }

    #[tokio::test]
    async fn doctor_does_not_call_a_failing_keychain_readable() {
        use crate::onboarding::secrets::{FallbackStore, FileSecretStore};
        struct Denied;
        impl SecretStore for Denied {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                anyhow::bail!("OS keychain unavailable: denied")
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("denied")
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("denied")
            }
        }
        let (d, p) = setup("openai", Some("http://127.0.0.1:1/v1"));
        let store = FallbackStore {
            primary: Box::new(Denied),
            fallback: Box::new(FileSecretStore {
                path: d.path().join("secrets.toml"),
            }),
        };
        let mut out = Vec::new();
        doctor(&p, &no_env, &store, &d.path().join("data"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("denied") && !t.contains("readable"), "{t}");
        store.set(&account_for("openai"), "sk-HIDDEN").unwrap();
        let mut out = Vec::new();
        doctor(&p, &no_env, &store, &d.path().join("data"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("the key is in secrets.toml"), "{t}");
        assert!(!t.contains("readable") && !t.contains("HIDDEN"), "{t}");
    }

    #[tokio::test]
    async fn doctor_on_a_host_without_a_keychain_finds_no_key() {
        struct NoService;
        impl SecretStore for NoService {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                Err(crate::onboarding::secrets::NoKeychain("no secret service".into()).into())
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let (d, p) = setup("openai", Some("http://127.0.0.1:1/v1"));
        let mut out = Vec::new();
        doctor(&p, &no_env, &NoService, &d.path().join("data"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert!(
            t.contains("no OS keychain") && t.contains("none found"),
            "{t}"
        );
        assert!(!t.contains("readable"), "{t}");
    }

    #[test]
    fn show_unconfigured() {
        let d = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let code = config_show(
            &d.path().join("c.toml"),
            &no_env,
            &MemorySecretStore::default(),
            &mut out,
        );
        assert_eq!(code, 0);
        assert!(String::from_utf8(out).unwrap().contains("pipishrimp login"));
    }

    #[test]
    fn logout_with_yes_deletes_key_and_config() {
        let (_d, p) = setup("openai", None);
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-x").unwrap();
        store.set(&account_for("groq"), "gsk").unwrap();
        let mut out = Vec::new();
        let code = logout(&store, &p, None, true, &mut std::io::empty(), &mut out);
        assert_eq!(code, 0);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("removed the saved API key for OpenAI"), "{s}");
        assert_eq!(store.get(&account_for("openai")).unwrap(), None);
        assert!(
            store.get(&account_for("groq")).unwrap().is_some(),
            "other keys untouched"
        );
        assert_eq!(config::load_from(&p).unwrap().unwrap(), Config::default());
    }

    #[test]
    fn logout_keeps_the_plugin_registry_setting() {
        let (_d, p) = setup("openai", None);
        let mut cfg = config::load_from(&p).unwrap().unwrap();
        cfg.plugins = Some(config::PluginSettings {
            registry: Some("https://example.org/index.json".into()),
            signatures: Some("required".into()),
            trusted_keys: vec![config::TrustedKeyEntry {
                id: "k".into(),
                public_key: "RWQfake".into(),
                comment: None,
            }],
        });
        config::save_to(&p, &cfg).unwrap();
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-x").unwrap();
        let code = logout(
            &store,
            &p,
            None,
            true,
            &mut std::io::empty(),
            &mut Vec::new(),
        );
        assert_eq!(code, 0);
        let after = config::load_from(&p).unwrap().unwrap();
        assert_eq!(after.provider, None);
        let plugins = after.plugins.unwrap();
        assert_eq!(
            plugins.registry.as_deref(),
            Some("https://example.org/index.json")
        );
        assert_eq!(plugins.signatures.as_deref(), Some("required"));
        assert_eq!(plugins.trusted_keys[0].id, "k");
    }

    #[test]
    fn logout_other_provider_keeps_config() {
        let (_d, p) = setup("openai", None);
        let store = MemorySecretStore::default();
        store.set(&account_for("groq"), "gsk").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            logout(
                &store,
                &p,
                Some("groq"),
                true,
                &mut std::io::empty(),
                &mut out
            ),
            0
        );
        assert_eq!(store.get(&account_for("groq")).unwrap(), None);
        assert_eq!(
            config::load_from(&p).unwrap().unwrap().provider.as_deref(),
            Some("openai")
        );
    }

    #[test]
    fn logout_prompts_without_yes() {
        let (_d, p) = setup("openai", None);
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-x").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            logout(&store, &p, None, false, &mut "n\n".as_bytes(), &mut out),
            1
        );
        assert!(store.get(&account_for("openai")).unwrap().is_some());
        assert!(String::from_utf8(out).unwrap().contains("[y/N]"));
        let mut out = Vec::new();
        assert_eq!(
            logout(&store, &p, None, false, &mut "y\n".as_bytes(), &mut out),
            0
        );
        assert_eq!(store.get(&account_for("openai")).unwrap(), None);
    }

    #[test]
    fn logout_with_broken_keychain_and_fallback_file() {
        use crate::onboarding::secrets::{FallbackStore, FileSecretStore};
        struct BrokenKeychain;
        impl SecretStore for BrokenKeychain {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                anyhow::bail!("OS keychain unavailable")
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("OS keychain unavailable")
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                anyhow::bail!("OS keychain unavailable")
            }
        }
        let (d, p) = setup("openai", None);
        let store = FallbackStore {
            primary: Box::new(BrokenKeychain),
            fallback: Box::new(FileSecretStore {
                path: d.path().join("secrets.toml"),
            }),
        };
        // No fallback entry: logout must fail and leave config.toml intact.
        let mut out = Vec::new();
        assert_eq!(
            logout(&store, &p, None, true, &mut std::io::empty(), &mut out),
            1
        );
        assert_eq!(
            config::load_from(&p).unwrap().unwrap().provider.as_deref(),
            Some("openai")
        );

        // Key stored in fallback file: logout deletes it, clears config.toml, exits 0.
        store.set(&account_for("openai"), "sk-fallback").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            logout(&store, &p, None, true, &mut std::io::empty(), &mut out),
            0,
            "{}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(store.fallback.get(&account_for("openai")).unwrap(), None);
        assert_eq!(config::load_from(&p).unwrap().unwrap(), Config::default());
    }

    #[tokio::test]
    async fn models_reports_corrupt_config() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "provider = [broken\n").unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = models(
            &p,
            &no_env,
            &MemorySecretStore::default(),
            Some("openai"),
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 1);
        assert!(out.is_empty());
        let e = String::from_utf8(err).unwrap();
        assert!(e.contains("cannot read"), "{e}");
    }

    #[test]
    fn logout_errors() {
        let d = tempfile::tempdir().unwrap();
        let store = MemorySecretStore::default();
        let mut out = Vec::new();
        assert_eq!(
            logout(
                &store,
                &d.path().join("c.toml"),
                None,
                true,
                &mut std::io::empty(),
                &mut out
            ),
            1
        );
        assert_eq!(
            logout(
                &store,
                &d.path().join("c.toml"),
                Some("nope"),
                true,
                &mut std::io::empty(),
                &mut out
            ),
            2
        );
    }

    #[test]
    fn logout_with_an_unreadable_config_says_so() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, "provider = [broken\n").unwrap();
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-x").unwrap();
        let mut out = Vec::new();
        let code = logout(&store, &p, None, true, &mut std::io::empty(), &mut out);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(code, 1);
        assert!(s.contains("cannot read"), "{s}");
        assert!(store.get(&account_for("openai")).unwrap().is_some());

        let mut out = Vec::new();
        let code = logout(
            &store,
            &p,
            Some("openai"),
            true,
            &mut std::io::empty(),
            &mut out,
        );
        let s = String::from_utf8(out).unwrap();
        assert_eq!(code, 0);
        assert!(s.contains("could not be checked"), "{s}");
        assert_eq!(store.get(&account_for("openai")).unwrap(), None);
    }

    #[test]
    fn doctor_lists_skipped_command_files_without_any_plugin() {
        let t = tempfile::tempdir().unwrap();
        let paths = pipishrimp_plugins::Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        std::fs::create_dir_all(paths.config_dir.join("commands")).unwrap();
        std::fs::write(paths.config_dir.join("commands/Review.md"), "x").unwrap();
        let mut out = Vec::new();
        let mut c = Check {
            out: &mut out,
            failed: false,
        };
        doctor_plugins(&mut c, &paths);
        assert!(!c.failed);
        let s = String::from_utf8(out).unwrap();
        assert!(
            s.contains("none installed") && s.contains("Review.md"),
            "{s}"
        );
    }

    #[tokio::test]
    async fn doctor_all_green_and_key_never_printed() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&s)
            .await;
        let (d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-HIDDEN-0000").unwrap();
        let mut out = Vec::new();
        let code = doctor(&p, &no_env, &store, &d.path().join("data"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert_eq!(code, 0, "{t}");
        assert!(t.contains("all checks passed") && !t.contains(BAD));
        assert!(!t.contains("HIDDEN"));
    }

    #[tokio::test]
    async fn doctor_env_key_never_reads_keychain() {
        struct Panics;
        impl SecretStore for Panics {
            fn get(&self, _: &str) -> anyhow::Result<Option<String>> {
                panic!("keychain read");
            }
            fn set(&self, _: &str, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn delete(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&s)
            .await;
        let (d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let env = |k: &str| (k == "OPENAI_API_KEY").then(|| "sk-ENVKEY-1".to_string());
        let mut out = Vec::new();
        doctor(&p, &env, &Panics, &d.path().join("data"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert!(
            t.contains("from $OPENAI_API_KEY") && !t.contains("ENVKEY"),
            "{t}"
        );
        // no provider configured: no keychain probe either
        let d2 = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        doctor(
            &d2.path().join("none.toml"),
            &no_env,
            &Panics,
            d2.path(),
            &mut out,
        )
        .await;
    }

    #[tokio::test]
    async fn doctor_reports_failures_with_fixes() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&s)
            .await;
        let (d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-bad").unwrap();
        let mut out = Vec::new();
        // data dir is a path under a regular file -> not writable
        let file = d.path().join("afile");
        std::fs::write(&file, "x").unwrap();
        let code = doctor(&p, &no_env, &store, &file.join("sub"), &mut out).await;
        let t = String::from_utf8(out).unwrap();
        assert_eq!(code, 1);
        assert!(
            t.contains("provider reachable") && t.contains("key rejected (HTTP 401)"),
            "{t}"
        );
        assert!(t.contains("database location") && t.contains("not writable"));
        assert!(t.matches("fix:").count() >= 2);
    }

    async fn models_server(ids: &[&str]) -> MockServer {
        let s = MockServer::start().await;
        let data: Vec<_> = ids.iter().map(|i| serde_json::json!({"id": i})).collect();
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": data })),
            )
            .mount(&s)
            .await;
        s
    }

    fn keyed_store(p: &str) -> MemorySecretStore {
        let st = MemorySecretStore::default();
        st.set(&account_for(p), "sk-k").unwrap();
        st
    }

    #[tokio::test]
    async fn models_lists_newest_first_and_marks_current() {
        let s = models_server(&["m3", "m2", "m1"]).await;
        let (_d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            models(
                &p,
                &no_env,
                &keyed_store("openai"),
                None,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let o = String::from_utf8(out).unwrap();
        assert_eq!(o, "  m3\n  m2\n* m1\n");
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert!(!o.contains("sk-k"));
    }

    #[tokio::test]
    async fn models_falls_back_to_suggestions_with_note() {
        let (_d, p) = setup("anthropic", Some("http://127.0.0.1:1/v1"));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = models(
            &p,
            &no_env,
            &keyed_store("anthropic"),
            None,
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, 0);
        let (o, e) = (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        );
        assert!(
            o.contains(
                crate::onboarding::providers::find("anthropic")
                    .unwrap()
                    .models[0]
            ),
            "{o}"
        );
        assert!(e.contains("could not fetch the live model list"), "{e}");
        assert!(!e.contains("sk-k"));
        // no key at all
        let (mut out, mut err) = (Vec::new(), Vec::new());
        models(
            &p,
            &no_env,
            &MemorySecretStore::default(),
            None,
            &mut out,
            &mut err,
        )
        .await;
        assert!(String::from_utf8(err).unwrap().contains("no API key"));
    }

    #[tokio::test]
    async fn set_model_validates_but_never_blocks() {
        let s = models_server(&["good"]).await;
        let (_d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let store = keyed_store("openai");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_model(&p, &no_env, &store, "good", &mut out, &mut err).await,
            0
        );
        assert_eq!(String::from_utf8(out).unwrap(), "model: m1 -> good\n");
        assert!(err.is_empty());
        assert_eq!(
            config::load_from(&p).unwrap().unwrap().model.as_deref(),
            Some("good")
        );
        // unknown to the live list: warn, still saved
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_model(&p, &no_env, &store, "bad", &mut out, &mut err).await,
            0
        );
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("not in the provider's live model list"));
        assert_eq!(
            config::load_from(&p).unwrap().unwrap().model.as_deref(),
            Some("bad")
        );
        // list unavailable (no key): warn, still saved
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_model(
                &p,
                &no_env,
                &MemorySecretStore::default(),
                "x",
                &mut out,
                &mut err
            )
            .await,
            0
        );
        assert!(String::from_utf8(err).unwrap().contains("could not verify"));
        assert_eq!(
            config::load_from(&p).unwrap().unwrap().model.as_deref(),
            Some("x")
        );
        // no provider configured
        let d2 = tempfile::tempdir().unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_model(
                &d2.path().join("c.toml"),
                &no_env,
                &store,
                "x",
                &mut out,
                &mut err
            )
            .await,
            1
        );
    }

    #[test]
    fn set_provider_resets_model_only_on_change() {
        let (_d, p) = setup("openai", Some("https://x.example/v1"));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(config_set_provider(&p, "openai", &mut out, &mut err), 0);
        let c = config::load_from(&p).unwrap().unwrap();
        assert_eq!(
            (c.model.as_deref(), c.base_url.as_deref()),
            (Some("m1"), Some("https://x.example/v1"))
        );
        let mut out = Vec::new();
        assert_eq!(config_set_provider(&p, "groq", &mut out, &mut err), 0);
        let c = config::load_from(&p).unwrap().unwrap();
        assert_eq!(
            (c.provider.as_deref(), c.model, c.base_url),
            (Some("groq"), None, None)
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("provider: openai -> groq"));
        assert_eq!(
            config_set_provider(&p, "nope", &mut Vec::new(), &mut err),
            2
        );
    }

    #[test]
    fn set_provider_keeps_the_plugin_settings() {
        let (_d, p) = setup("openai", None);
        let mut cfg = config::load_from(&p).unwrap().unwrap();
        cfg.plugins = Some(config::PluginSettings {
            signatures: Some("required".into()),
            trusted_keys: vec![config::TrustedKeyEntry {
                id: "k".into(),
                public_key: "RWQfake".into(),
                comment: None,
            }],
            ..Default::default()
        });
        config::save_to(&p, &cfg).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(config_set_provider(&p, "groq", &mut out, &mut err), 0);
        let after = config::load_from(&p).unwrap().unwrap();
        assert_eq!(after.provider.as_deref(), Some("groq"));
        let pl = after.plugins.unwrap();
        assert_eq!(pl.signatures.as_deref(), Some("required"));
        assert_eq!(pl.trusted_keys.len(), 1);
    }

    #[test]
    fn set_provider_keeps_unrelated_settings_and_drops_a_suggested_worker_model() {
        let (_d, p) = setup("anthropic", None);
        let mut cfg = config::load_from(&p).unwrap().unwrap();
        cfg.mouse = true;
        cfg.effort = Some("high".into());
        cfg.orchestrator = Some(config::OrchestratorSettings {
            enabled: true,
            default_worker_model: Some("claude-haiku-5-5".into()),
            worker_model_chosen: false,
            ..Default::default()
        });
        config::save_to(&p, &cfg).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(config_set_provider(&p, "openai", &mut out, &mut err), 0);
        let after = config::load_from(&p).unwrap().unwrap();
        assert!(after.mouse);
        assert_eq!(after.effort.as_deref(), Some("high"));
        let o = after.orchestrator.unwrap();
        assert!(o.enabled);
        assert_eq!(
            o.default_worker_model, None,
            "an anthropic suggestion on openai"
        );
        // A model the user chose is theirs to change.
        let mut cfg = config::load_from(&p).unwrap().unwrap();
        cfg.orchestrator = Some(config::OrchestratorSettings {
            default_worker_model: Some("gpt-mini".into()),
            worker_model_chosen: true,
            ..Default::default()
        });
        config::save_to(&p, &cfg).unwrap();
        assert_eq!(config_set_provider(&p, "groq", &mut out, &mut err), 0);
        let o = config::load_from(&p)
            .unwrap()
            .unwrap()
            .orchestrator
            .unwrap();
        assert_eq!(o.default_worker_model.as_deref(), Some("gpt-mini"));
    }

    #[test]
    fn doctor_signatures_reports_policy_keys_and_unverified_plugins() {
        use pipishrimp_plugins::{install, Consent, InstallExtra, InstallOptions, Paths};
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let run = |cfg: Option<&Config>, env: Option<&'static str>| {
            let mut out = Vec::new();
            let failed = {
                let mut c = Check {
                    out: &mut out,
                    failed: false,
                };
                doctor_signatures(&mut c, &paths, cfg, &move |_| env.map(String::from));
                c.failed
            };
            (failed, String::from_utf8(out).unwrap())
        };
        let (failed, s) = run(None, None);
        assert!(
            !failed && s.contains("policy if_present, 0 trusted key(s)"),
            "{s}"
        );
        let (failed, s) = run(None, Some("bogus"));
        assert!(failed && s.contains("PIPISHRIMP_PLUGIN_SIGNATURES"), "{s}");

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let mk = |verified_by: Option<&str>| {
            install(
                &paths,
                &fixture,
                InstallOptions {
                    link: false,
                    force: true,
                    cli_version: crate::plugin_cmds::CLI_VERSION.into(),
                    reserved_commands: vec![],
                    consent: Consent::Yes,
                    extra: InstallExtra {
                        source_label: Some("registry:/r/index.json".into()),
                        verified_by: verified_by.map(String::from),
                        ..Default::default()
                    },
                },
                &mut Vec::new(),
            )
            .unwrap()
            .unwrap();
        };
        // unverified registry plugin: a warning, not a failure
        mk(None);
        let (failed, s) = run(None, None);
        assert!(
            !failed
                && s.contains("! plugin signatures")
                && s.contains("docs-skills 1.0.0")
                && s.contains("without a verified signature"),
            "{s}"
        );
        // under `required` it fails
        let required = Config {
            plugins: Some(config::PluginSettings {
                signatures: Some("required".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (failed, s) = run(Some(&required), None);
        assert!(failed && s.contains("policy required"), "{s}");
        // verified: passes
        mk(Some("team"));
        let (failed, s) = run(Some(&required), None);
        assert!(!failed && !s.contains("without a verified"), "{s}");
    }

    #[tokio::test]
    async fn doctor_flags_retired_model() {
        let s = models_server(&["other"]).await;
        let (d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let mut out = Vec::new();
        let code = doctor(
            &p,
            &no_env,
            &keyed_store("openai"),
            &d.path().join("data"),
            &mut out,
        )
        .await;
        let t = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{t}");
        assert!(
            t.contains("configured model")
                && t.contains("m1 is not in the provider's live model list"),
            "{t}"
        );
        assert!(t.contains("pipishrimp config set model"));
        // present model passes
        let s = models_server(&["m1"]).await;
        let (d, p) = setup("openai", Some(&format!("{}/v1", s.uri())));
        let mut out = Vec::new();
        assert_eq!(
            doctor(
                &p,
                &no_env,
                &keyed_store("openai"),
                &d.path().join("data"),
                &mut out
            )
            .await,
            0
        );
        assert!(String::from_utf8(out).unwrap().contains("m1 is available"));
    }

    #[tokio::test]
    async fn doctor_without_config() {
        let d = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let code = doctor(
            &d.path().join("c.toml"),
            &no_env,
            &MemorySecretStore::default(),
            d.path(),
            &mut out,
        )
        .await;
        let t = String::from_utf8(out).unwrap();
        assert_eq!(code, 1);
        assert!(t.contains("not found") && t.contains("skipped"), "{t}");
    }

    #[tokio::test]
    async fn config_set_orchestrator_suggests_a_haiku_and_keeps_other_settings() {
        let s = models_server(&["claude-opus-9", "claude-haiku-9", "claude-sonnet-9"]).await;
        let (_d, p) = setup("anthropic", Some(&format!("{}/v1", s.uri())));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = config_set_orchestrator(
            &p,
            &no_env,
            &keyed_store("anthropic"),
            true,
            &mut out,
            &mut err,
        )
        .await;
        let (o, e) = (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        );
        assert_eq!(code, 0, "{e}");
        assert!(
            o.contains("orchestrator: off -> on") && o.contains("claude-haiku-9"),
            "{o}"
        );
        let cfg = config::load_from(&p).unwrap().unwrap();
        assert_eq!(cfg.model.as_deref(), Some("m1"));
        let orch = cfg.orchestrator.unwrap();
        assert!(orch.enabled);
        assert_eq!(orch.default_worker_model.as_deref(), Some("claude-haiku-9"));
        // switching off keeps the worker model; switching on again does not re-suggest over it
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_orchestrator(
                &p,
                &no_env,
                &keyed_store("anthropic"),
                false,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let o = config::load_from(&p)
            .unwrap()
            .unwrap()
            .orchestrator
            .unwrap();
        assert!(!o.enabled && o.default_worker_model.as_deref() == Some("claude-haiku-9"));
    }

    #[tokio::test]
    async fn config_set_orchestrator_for_other_providers_does_not_guess() {
        let (_d, p) = setup("openai", Some("http://127.0.0.1:1/v1"));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_orchestrator(
                &p,
                &no_env,
                &MemorySecretStore::default(),
                true,
                &mut out,
                &mut err
            )
            .await,
            0
        );
        let o = config::load_from(&p)
            .unwrap()
            .unwrap()
            .orchestrator
            .unwrap();
        assert!(o.enabled && o.default_worker_model.is_none());
    }

    #[test]
    fn worker_model_and_show_block() {
        let (_d, p) = setup("openai", None);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            config_set_worker_model(&p, "explore", "cheap-1", &mut out, &mut err),
            0
        );
        assert_eq!(
            config_set_worker_model(&p, "default", "cheap-2", &mut out, &mut err),
            0
        );
        assert_eq!(
            config_set_worker_model(&p, "boss", "x", &mut out, &mut err),
            2
        );
        assert!(String::from_utf8_lossy(&err).contains("unknown role"));
        let mut out = Vec::new();
        assert_eq!(
            config_show(&p, &no_env, &MemorySecretStore::default(), &mut out),
            0
        );
        let t = String::from_utf8(out).unwrap();
        assert!(
            t.contains("orchestrator: off")
                && t.contains("explore=cheap-1")
                && t.contains("cheap-2"),
            "{t}"
        );
        assert!(t.contains("model:       m1"));
    }

    #[test]
    fn show_without_orchestrator_section_says_off() {
        let (_d, p) = setup("openai", None);
        let mut out = Vec::new();
        config_show(&p, &no_env, &MemorySecretStore::default(), &mut out);
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("orchestrator: off"));
    }

    async fn doctor_text(data: &Path) -> (i32, String) {
        let (d, p) = setup("openai", None);
        let mut out = Vec::new();
        let code = doctor(&p, &no_env, &MemorySecretStore::default(), data, &mut out).await;
        drop(d);
        (code, String::from_utf8(out).unwrap())
    }

    fn seed_schema(db: &Path, versions: &[i64]) {
        let conn = pipishrimp_engine::database::rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);",
        )
        .unwrap();
        for v in versions {
            conn.execute("INSERT INTO schema_version VALUES (?1, 1)", [v])
                .unwrap();
        }
    }

    #[tokio::test]
    async fn doctor_database_none_current_and_newer() {
        let supported = pipishrimp_engine::database::latest_schema_version();
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("data.db");

        let (_, t) = doctor_text(d.path()).await;
        assert!(t.contains("is created at first use"), "{t}");
        assert!(!db.exists(), "doctor must never create the database");

        seed_schema(&db, &[supported]);
        let (_, t) = doctor_text(d.path()).await;
        assert!(
            t.contains(&format!(
                "schema v{supported}; this build supports up to v{supported}"
            )),
            "{t}"
        );
        assert!(!t.contains("newer pipishrimp"));

        let newer = supported + 1;
        seed_schema_add(&db, newer);
        let (code, t) = doctor_text(d.path()).await;
        assert_eq!(code, 1, "{t}");
        assert!(t.contains("written by a newer pipishrimp"), "{t}");
        assert!(t.contains(&format!("schema v{newer}")), "{t}");
        assert!(t.contains("fix: update pipishrimp"), "{t}");
    }

    fn seed_schema_add(db: &Path, v: i64) {
        pipishrimp_engine::database::rusqlite::Connection::open(db)
            .unwrap()
            .execute("INSERT INTO schema_version VALUES (?1, 1)", [v])
            .unwrap();
    }
}
