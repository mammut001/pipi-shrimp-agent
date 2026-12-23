//! `pipishrimp plugin install|list|info|enable|disable|remove`.
//! Exit codes: 0 ok, 1 failed or declined, 2 usage (including refusing to install
//! without confirmation on a non-interactive stdin).

use std::io::{BufRead, Write};
use std::path::Path;

use pipishrimp_plugins::install::{install, remove, set_enabled, set_env, Consent, InstallOptions};
use pipishrimp_plugins::manifest::valid_plugin_name;
use pipishrimp_plugins::{
    inspect_all, LoadOptions, Paths, PluginRegistry, PluginStatus, ProblemKind,
};

/// Version used for `[compat]` checks.
pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Slash commands a plugin may never provide (built-in TUI commands plus names
/// reserved for the CLI's own features).
pub const BUILTIN_SLASH_COMMANDS: &[&str] = &[
    "sessions",
    "resume",
    "new",
    "provider",
    "retry",
    "model",
    "context",
    "orchestrate",
    "orchestrator",
    "agents",
    "compact",
    "help",
    "quit",
    "exit",
    "clear",
    "config",
    "login",
    "logout",
    "models",
    "doctor",
    "plugin",
    "plugins",
    "skills",
];

/// [`BUILTIN_SLASH_COMMANDS`] plus every name and alias of the chat's own commands, so a plugin
/// or a command file can never define one that the chat would swallow.
pub fn reserved_commands() -> Vec<String> {
    let mut names: Vec<String> = BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    for n in crate::tui::commands::builtin_names_and_aliases() {
        if !names.iter().any(|x| x == n) {
            names.push(n.to_string());
        }
    }
    names
}

/// Registry for this process: honours `PIPISHRIMP_NO_PLUGINS` (set by `--no-plugins`).
pub fn load_registry() -> PluginRegistry {
    PluginRegistry::load(load_options())
}

/// The options [`load_registry`] uses: the current folder is the project.
pub fn load_options() -> LoadOptions {
    LoadOptions::new(CLI_VERSION, reserved_commands())
}

/// Autocomplete entries for the TUI. A command another plugin also defines is only reachable as
/// `/plugin:name`, so that is the name offered for it; otherwise the bare `/name`.
pub fn tui_command_entries(reg: &PluginRegistry) -> Vec<crate::tui::commands::CommandEntry> {
    use crate::tui::commands::{ArgKind, CommandEntry};
    reg.commands()
        .iter()
        .map(|c| {
            let name = if c.ambiguous {
                &c.qualified_name
            } else {
                &c.name
            };
            let mut e = CommandEntry::plugin(&c.plugin, name, &c.description);
            if let Some(hint) = &c.argument_hint {
                e.argument_hint = Some(hint.clone());
                e.arg_kind = ArgKind::Free;
            }
            e
        })
        .collect()
}

/// Commands of published plugins that are not installed yet: `(plugin, command, description)`.
/// Typing one offers the install (TUI and desktop), so both list them with the installed ones.
/// Empty with `--no-plugins`.
pub fn installable_commands() -> Vec<(String, String, String)> {
    let Some(ctx) = process_suggest_ctx() else {
        return vec![];
    };
    pipishrimp_plugins::suggest::installable(pipishrimp_plugins::suggest::embedded(), &ctx)
        .into_iter()
        .map(|(h, c)| (h.name.clone(), c, h.description.clone()))
        .collect()
}

/// The description shown for a command whose plugin is not installed yet.
pub fn installable_description(plugin: &str, description: &str) -> String {
    format!("{description} (\"{plugin}\" plugin, not installed: asks first)")
}

/// [`installable_commands`] as TUI autocomplete entries (they take the task as an argument).
pub fn tui_installable_entries() -> Vec<crate::tui::commands::CommandEntry> {
    use crate::tui::commands::{ArgKind, CommandEntry};
    installable_commands()
        .into_iter()
        .map(|(plugin, name, description)| {
            let mut e = CommandEntry::plugin(
                &plugin,
                &name,
                &installable_description(&plugin, &description),
            );
            e.arg_kind = ArgKind::Free;
            e.arg_required = true;
            e
        })
        .collect()
}

/// What the suggestion matcher needs from disk: installed and dismissed plugins, and the
/// built-in command names (which are never "unknown").
pub fn suggest_ctx(paths: &Paths) -> pipishrimp_plugins::suggest::SuggestCtx {
    let mut c = pipishrimp_plugins::suggest::SuggestCtx::from_state(paths);
    c.builtin = BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    c
}

/// The uninstalled plugin that provides the unknown command in `prompt` (`/review x` ->
/// `("docs-skills", "review")`). `None` when plugins are disabled, nothing matches, the plugin is
/// installed or the user said no to it before.
pub fn missing_plugin(prompt: &str) -> Option<(String, String)> {
    if pipishrimp_plugins::truthy(
        std::env::var(pipishrimp_plugins::DISABLE_ENV)
            .ok()
            .as_deref(),
    ) {
        return None;
    }
    let paths = Paths::from_env()?;
    let ctx = suggest_ctx(&paths);
    let h = pipishrimp_plugins::suggest::match_command(
        prompt,
        pipishrimp_plugins::suggest::embedded(),
        &ctx,
    )?;
    let word = pipishrimp_plugins::suggest::command_word(prompt)?;
    Some((h.name.clone(), word))
}

/// Stderr hint for headless `run "/review x"` when `/review` is an unknown command that an
/// uninstalled plugin is known to provide (see [`missing_plugin`]).
pub fn headless_hint(prompt: &str) -> Option<String> {
    let (plugin, word) = missing_plugin(prompt)?;
    Some(pipishrimp_plugins::suggest::headless_hint(&word, &plugin))
}

/// The installed command a mistyped `/name` was probably meant to be. `None` when the first word
/// is a path, a known command, or not close to any command: the prompt is plain text then.
pub fn command_typo(prompt: &str, plugins: &pipishrimp_plugins::PluginRegistry) -> Option<String> {
    let word = prompt.split_whitespace().next()?;
    let typed = word.strip_prefix('/')?;
    // Command names are ASCII; anything else is text, such as `/review` run into Chinese.
    let name_like = |c: char| c.is_ascii_alphanumeric() || "-_:".contains(c);
    if typed.is_empty() || !typed.chars().all(name_like) || std::path::Path::new(word).exists() {
        return None;
    }
    let commands = plugins.commands();
    if commands
        .iter()
        .any(|c| c.name == typed || c.qualified_name == typed)
        || reserved_commands().iter().any(|n| n == typed)
        || typed == "init"
    {
        return None;
    }
    commands
        .iter()
        .map(|c| {
            if c.ambiguous {
                &c.qualified_name
            } else {
                &c.name
            }
        })
        .filter_map(|name| {
            let allowed = match name.chars().count() {
                0..=2 => 0,
                3..=5 => 1,
                _ => 2,
            };
            let d = crate::tui::commands::edit_distance(typed, name);
            (d <= allowed).then_some((d, name))
        })
        .min()
        .map(|(_, name)| name.clone())
}

/// [`suggest_ctx`] for this process; `None` when plugins are disabled (`--no-plugins`).
pub fn process_suggest_ctx() -> Option<pipishrimp_plugins::suggest::SuggestCtx> {
    if pipishrimp_plugins::truthy(
        std::env::var(pipishrimp_plugins::DISABLE_ENV)
            .ok()
            .as_deref(),
    ) {
        return None;
    }
    Some(match Paths::from_env() {
        Some(p) => suggest_ctx(&p),
        None => pipishrimp_plugins::suggest::SuggestCtx {
            builtin: BUILTIN_SLASH_COMMANDS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ..Default::default()
        },
    })
}

/// Text for the TUI `/plugins` command: installed plugins with their state.
pub fn plugins_summary() -> String {
    let Some(paths) = Paths::from_env() else {
        return "no config/data directory available".into();
    };
    plugins_summary_for(&paths)
}

pub fn plugins_summary_for(paths: &Paths) -> String {
    let list = match inspect_all(paths, CLI_VERSION) {
        Ok(l) => l,
        Err(e) => return format!("{e:#}"),
    };
    if list.is_empty() {
        return "no plugins installed. Browse the registry with `pipishrimp plugin search`, install with `pipishrimp plugin install <name>`".into();
    }
    let mut lines = vec![format!("{} plugin(s) installed:", list.len())];
    for s in &list {
        let state = match (&s.problem, s.enabled) {
            (Some(p), _) => format!("problem: {}", p.message),
            (None, true) => "enabled".into(),
            (None, false) => "disabled".into(),
        };
        let provides = s
            .manifest
            .as_ref()
            .map(|m| m.provides())
            .unwrap_or_default();
        let origin = if s.linked {
            "linked".to_string()
        } else if s.source.starts_with("registry:") {
            "registry".into()
        } else {
            "local".into()
        };
        lines.push(format!(
            "  {} {}  {state}  {provides}  ({origin})",
            s.name, s.version
        ));
    }
    lines.push(
        "manage with `pipishrimp plugin ...` (search, install, update, enable, disable, remove)"
            .into(),
    );
    lines.join("\n")
}

fn no_dirs(err: &mut dyn Write) -> i32 {
    let _ = writeln!(err, "error: no config/data directory available (set PIPISHRIMP_CONFIG_DIR and PIPI_SHRIMP_DATA_DIR)");
    1
}

pub fn install_cmd(
    paths: &Paths,
    src: &Path,
    (link, force, yes): (bool, bool, bool),
    stdin_is_terminal: bool,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let consent = if yes {
        Consent::Yes
    } else if stdin_is_terminal {
        Consent::Prompt(stdin)
    } else {
        Consent::NonInteractive
    };
    let refused = matches!(consent, Consent::NonInteractive);
    let opts = InstallOptions {
        link,
        force,
        cli_version: CLI_VERSION.into(),
        reserved_commands: reserved_commands(),
        consent,
        extra: Default::default(),
    };
    match install(paths, src, opts, out) {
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
            // 2 only for the missing confirmation; a broken or incompatible plugin is a failure (1).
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

fn provides_of(s: &PluginStatus) -> String {
    s.manifest
        .as_ref()
        .map(|m| m.provides())
        .unwrap_or_else(|| "?".into())
}

pub fn list_cmd(paths: &Paths, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let list = match inspect_all(paths, CLI_VERSION) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    if list.is_empty() {
        let _ = writeln!(
            out,
            "no plugins installed (try `pipishrimp plugin install <dir>`)"
        );
        return 0;
    }
    let rows: Vec<[String; 5]> = list
        .iter()
        .map(|s| {
            let source = source_of(s);
            [
                s.name.clone(),
                s.version.clone(),
                if s.enabled { "yes" } else { "no" }.into(),
                provides_of(s),
                source,
            ]
        })
        .collect();
    let head = ["NAME", "VERSION", "ENABLED", "PROVIDES", "SOURCE"];
    let mut w = head.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: [&str; 5]| {
        format!(
            "{:<a$}  {:<b$}  {:<c$}  {:<d$}  {}",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
            a = w[0],
            b = w[1],
            c = w[2],
            d = w[3]
        )
    };
    let _ = writeln!(out, "{}", line(head));
    for r in &rows {
        let _ = writeln!(out, "{}", line([&r[0], &r[1], &r[2], &r[3], &r[4]]));
    }
    for s in &list {
        if let Some(p) = &s.problem {
            let _ = writeln!(out, "! {} {}: {}", s.name, s.version, p.message);
        }
    }
    0
}

pub fn info_cmd(paths: &Paths, name: &str, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let list = match inspect_all(paths, CLI_VERSION) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            return 1;
        }
    };
    let Some(s) = list.iter().find(|s| s.name == name) else {
        let _ = writeln!(err, "error: plugin '{name}' is not installed");
        return 1;
    };
    let _ = writeln!(
        out,
        "{} {}{}",
        s.name,
        s.version,
        if s.enabled { "" } else { " (disabled)" }
    );
    let _ = writeln!(out, "  location: {}", s.dir.display());
    let _ = writeln!(out, "  source:   {}", source_of(s));
    let _ = writeln!(out, "  signature: {}", signature_status(paths, s));
    match &s.problem {
        Some(p) => {
            let _ = writeln!(
                out,
                "  status:   problem ({}): {}",
                kind_name(p.kind),
                p.message
            );
        }
        None => {
            let _ = writeln!(out, "  status:   ok");
        }
    }
    if let Some(m) = &s.manifest {
        if !m.plugin.description.is_empty() {
            let _ = writeln!(out, "  about:    {}", m.plugin.description);
        }
        if let Some(l) = &m.plugin.license {
            let _ = writeln!(out, "  license:  {l}");
        }
        let _ = writeln!(out, "  provides: {}", m.provides());
        for sk in &m.skills {
            let _ = writeln!(out, "    skill:   {}", sk.path);
        }
        for c in &m.commands {
            let _ = writeln!(out, "    command: /{} ({})", c.name, c.file);
        }
        crate::plugin_mcp_cmds::info_lines(paths, s, out);
        let p = &m.permissions;
        let list = |v: &[String]| {
            if v.is_empty() {
                "none".to_string()
            } else {
                v.join(", ")
            }
        };
        let _ = writeln!(
            out,
            "  declared permissions (not enforced in this version):"
        );
        let _ = writeln!(
            out,
            "    read: {} | write: {} | network: {} | exec: {} | env: {}",
            list(&p.fs_read),
            list(&p.fs_write),
            list(&p.network),
            if p.exec { "yes" } else { "no" },
            list(&p.env)
        );
    }
    if !s.env.is_empty() {
        let _ = writeln!(out, "  set with `plugin env`:");
        for (k, v) in &s.env {
            let _ = writeln!(out, "    {k}={}", shown_value(k, v));
        }
    }
    0
}

/// A `plugin env` value as printed: credentials are only said to be there (the output ends up in
/// bug reports and in what the agent reads).
fn shown_value(name: &str, value: &str) -> String {
    if pipishrimp_plugins::mcp::is_secret_name(name) && !value.is_empty() {
        format!("(set, {} characters)", value.chars().count())
    } else {
        value.to_string()
    }
}

/// Start of the description `mcp add` writes into `plugin.toml`. The temp folder is deleted, so
/// this is how an already-installed record is recognised when its stored path lacks the marker.
const MCP_ADD_DESCRIPTION: &str = "MCP server added with `pipishrimp mcp add`";

/// Shown instead of a deleted `mcp add` temp folder.
const MCP_ADD_SOURCE: &str = "added with `mcp add`";

fn mcp_add_record(source: &str, description: Option<&str>) -> bool {
    // The temp directory name (`pipishrimp-mcp-…`) is in the lock `source` of current installs.
    source.contains("pipishrimp-mcp-")
        || description.is_some_and(|d| d.starts_with(MCP_ADD_DESCRIPTION))
}

/// `mcp add` installs from a private temp folder that is deleted right after: naming that folder as
/// the source points at nothing, so say what made the plugin.
pub fn source_label(source: &str) -> String {
    shown_source(source, None)
}

fn shown_source(source: &str, description: Option<&str>) -> String {
    if mcp_add_record(source, description) {
        MCP_ADD_SOURCE.to_string()
    } else {
        source.to_string()
    }
}

fn source_of(s: &PluginStatus) -> String {
    let label = shown_source(
        &s.source,
        s.manifest.as_ref().map(|m| m.plugin.description.as_str()),
    );
    if s.linked {
        format!("{label} (linked)")
    } else {
        label
    }
}

/// Signature status of an installed version, from the lock file (what was verified at install).
pub fn signature_status(paths: &Paths, s: &PluginStatus) -> String {
    if s.linked || !s.source.starts_with("registry:") {
        return "n/a (not installed from a registry)".into();
    }
    let by = pipishrimp_plugins::state::load_lock(paths)
        .ok()
        .and_then(|l| {
            l.find(&s.name, &s.version)
                .and_then(|e| e.verified_by.clone())
        });
    match by {
        Some(k) => format!("verified by trusted key '{k}' when it was installed"),
        None => "not verified (installed without a verified signature)".into(),
    }
}

fn kind_name(k: ProblemKind) -> &'static str {
    match k {
        ProblemKind::Missing => "missing",
        ProblemKind::Checksum => "checksum",
        ProblemKind::Invalid => "invalid",
        ProblemKind::Compat => "compat",
    }
}

pub fn enable_cmd(
    paths: &Paths,
    name: &str,
    enabled: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    match set_enabled(paths, name, enabled) {
        Ok(()) => {
            let _ = writeln!(
                out,
                "{name}: {}",
                if enabled { "enabled" } else { "disabled" }
            );
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            1
        }
    }
}

/// `plugin env <name> [KEY=VALUE ...] [--unset KEY ...]`: prints the settings after the change.
pub fn env_cmd(
    paths: &Paths,
    name: &str,
    settings: &[String],
    unset: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let mut set = Vec::new();
    for s in settings {
        match s.split_once('=') {
            Some((k, v)) if !k.is_empty() => set.push((k.to_string(), v.to_string())),
            _ => {
                let _ = writeln!(err, "error: '{s}' is not KEY=VALUE");
                return 2;
            }
        }
    }
    match set_env(paths, name, &set, unset) {
        Ok(env) => {
            if env.is_empty() {
                let _ = writeln!(
                    out,
                    "{name}: no variables set (it reads them from your environment)"
                );
            }
            for (k, v) in &env {
                let _ = writeln!(out, "{k}={}", shown_value(k, v));
            }
            if !set.is_empty() || !unset.is_empty() {
                let _ = writeln!(
                    out,
                    "used from the next message on (a running session restarts the plugin's servers)"
                );
            }
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            1
        }
    }
}

pub fn remove_cmd(paths: &Paths, name: &str, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if !valid_plugin_name(name) {
        let _ = writeln!(err, "error: invalid plugin name '{name}'");
        return 2;
    }
    match remove(paths, name) {
        Ok(()) => {
            let _ = writeln!(out, "removed {name}");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "error: {e:#}");
            1
        }
    }
}

/// Resolve default paths or print an error.
pub fn paths_or_err(err: &mut dyn Write) -> Result<Paths, i32> {
    Paths::from_env().ok_or_else(|| no_dirs(err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_chat_command_and_alias_is_reserved() {
        let r = reserved_commands();
        for n in crate::tui::commands::builtin_names_and_aliases() {
            assert!(r.iter().any(|x| x == n), "{n}");
        }
        for n in ["diff", "mode", "export", "goal", "cd", "permissions"] {
            assert!(r.iter().any(|x| x == n), "{n}");
        }
    }

    #[test]
    fn a_broken_plugin_is_a_failure_not_a_missing_confirmation() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let broken = t.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("plugin.toml"), "this is not a manifest = [").unwrap();
        let run = |src: &std::path::Path| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = install_cmd(
                &paths,
                src,
                (false, false, false),
                false,
                &mut std::io::empty(),
                &mut out,
                &mut err,
            );
            (code, String::from_utf8(err).unwrap())
        };
        let (code, err) = run(&broken);
        assert_eq!(code, 1, "{err}");
        // A valid plugin without --yes and without a terminal: the confirmation is missing (2).
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let (code, err) = run(&fixture);
        assert_eq!(code, 2, "{err}");
    }

    #[test]
    fn plugins_summary_lists_state() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let s = plugins_summary_for(&paths);
        assert!(
            s.contains("no plugins installed") && s.contains("plugin search"),
            "{s}"
        );
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let r = install(
            &paths,
            &fixture,
            InstallOptions {
                link: false,
                force: false,
                cli_version: CLI_VERSION.into(),
                reserved_commands: reserved_commands(),
                consent: Consent::Yes,
                extra: Default::default(),
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert!(r.is_some());
        let s = plugins_summary_for(&paths);
        assert!(
            s.contains("docs-skills 1.0.0")
                && s.contains("enabled")
                && s.contains("1 skill, 1 command")
                && s.contains("(local)"),
            "{s}"
        );
        set_enabled(&paths, "docs-skills", false).unwrap();
        assert!(plugins_summary_for(&paths).contains("disabled"));
    }
}

#[cfg(test)]
mod source_label_tests {
    use super::*;

    #[test]
    fn an_mcp_add_temp_folder_is_not_shown_as_the_source() {
        assert_eq!(
            source_label("/var/folders/hv/T/pipishrimp-mcp-AbC123/fs"),
            "added with `mcp add`"
        );
        assert_eq!(source_label("/home/me/plugins/fs"), "/home/me/plugins/fs");
        assert_eq!(source_label("registry:fs"), "registry:fs");
    }

    #[test]
    fn list_and_info_name_an_mcp_add_plugin_even_when_the_temp_path_has_no_marker() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        install(
            &paths,
            &fixture,
            InstallOptions {
                link: false,
                force: false,
                cli_version: CLI_VERSION.into(),
                reserved_commands: reserved_commands(),
                consent: Consent::Yes,
                extra: Default::default(),
            },
            &mut Vec::new(),
        )
        .unwrap();
        let dir = paths.version_dir("docs-skills", "1.0.0");
        let toml_path = dir.join("plugin.toml");
        let text = std::fs::read_to_string(&toml_path).unwrap().replace(
            "Documentation writing skill and a /review prompt",
            "MCP server added with `pipishrimp mcp add`: npx example",
        );
        std::fs::write(&toml_path, text).unwrap();
        let mut lock = pipishrimp_plugins::state::load_lock(&paths).unwrap();
        let sha = pipishrimp_plugins::package::sha256_tree(&dir).unwrap();
        let entry = lock
            .plugins
            .iter_mut()
            .find(|e| e.name == "docs-skills")
            .unwrap();
        // No `pipishrimp-mcp-` in the path: only the description (kept in the installed package)
        // says this record came from `mcp add`. The folder itself is already gone.
        entry.source = "/tmp/gone-mcp-src/docs-skills".into();
        entry.sha256 = sha;
        pipishrimp_plugins::state::save_lock(&paths, &lock).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(list_cmd(&paths, &mut out, &mut err), 0);
        let listed = String::from_utf8(out).unwrap();
        assert!(listed.contains("added with `mcp add`"), "{listed}");
        assert!(!listed.contains("gone-mcp-src"), "{listed}");

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(info_cmd(&paths, "docs-skills", &mut out, &mut err), 0);
        let info = String::from_utf8(out).unwrap();
        assert!(info.contains("source:   added with `mcp add`"), "{info}");
        assert!(!info.contains("gone-mcp-src"), "{info}");
    }
}

#[cfg(test)]
mod shown_value_tests {
    use super::*;

    #[test]
    fn credentials_are_not_printed() {
        assert_eq!(
            shown_value("GITHUB_TOKEN", "ghp_abc"),
            "(set, 7 characters)"
        );
        assert_eq!(shown_value("PLAYWRIGHT_MCP_BROWSER", "msedge"), "msedge");
        assert_eq!(shown_value("API_TOKEN", ""), "");
    }
}
