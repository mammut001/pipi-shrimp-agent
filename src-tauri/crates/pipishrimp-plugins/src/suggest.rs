//! Suggestions ("offer to download when needed"): a small table of hints baked into the binary,
//! so suggesting needs no network. Clients list the suggested commands before their plugin is
//! installed ([`installable`]), and typing one offers the install ([`match_command`]).
//! `keywords` and `file_globs` are carried for later use.

use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

use crate::index::Suggest;
use crate::manifest::valid_plugin_name;
use crate::state::{load_state, save_state, Paths};

const EMBEDDED: &str = include_str!("../data/suggestions.json");

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Hint {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub suggest: Suggest,
}

#[derive(Deserialize)]
struct Table {
    plugins: Vec<Hint>,
}

/// Parse a hints table; entries with invalid names are dropped.
pub fn parse_hints(text: &str) -> Vec<Hint> {
    serde_json::from_str::<Table>(text)
        .map(|t| t.plugins)
        .unwrap_or_default()
        .into_iter()
        .filter(|h| valid_plugin_name(&h.name))
        .collect()
}

/// The hints compiled into this binary.
pub fn embedded() -> &'static [Hint] {
    static HINTS: OnceLock<Vec<Hint>> = OnceLock::new();
    HINTS.get_or_init(|| parse_hints(EMBEDDED))
}

/// What is already known about the user's plugins, read from `plugins.toml`.
#[derive(Debug, Clone, Default)]
pub struct SuggestCtx {
    /// Installed plugin names (enabled or not).
    pub installed: HashSet<String>,
    pub dismissed: HashSet<String>,
    /// Plugins already offered in this session.
    pub offered: HashSet<String>,
    /// Built-in command names (never offered, they are not unknown).
    pub builtin: HashSet<String>,
}

impl SuggestCtx {
    /// Installed and dismissed sets from the state file (an unreadable file counts as empty).
    pub fn from_state(paths: &Paths) -> SuggestCtx {
        let st = load_state(paths).unwrap_or_default();
        SuggestCtx {
            installed: st.plugins.keys().cloned().collect(),
            dismissed: st.suggestions.dismissed.iter().cloned().collect(),
            ..Default::default()
        }
    }
}

/// `/review args` -> `review` (lowercase, without a `plugin:` qualifier handling).
pub fn command_word(input: &str) -> Option<String> {
    let rest = input.trim().strip_prefix('/')?;
    let w = rest.split_whitespace().next()?;
    if w.contains('/') || w.contains(':') {
        return None;
    }
    Some(w.to_lowercase())
}

/// The hint whose suggested commands include the command typed in `input`, unless the plugin is
/// installed, dismissed or already offered this session, or the word is a built-in command.
pub fn match_command<'a>(input: &str, hints: &'a [Hint], ctx: &SuggestCtx) -> Option<&'a Hint> {
    let word = command_word(input)?;
    if ctx.builtin.contains(&word) {
        return None;
    }
    hints.iter().find(|h| {
        h.suggest
            .commands
            .iter()
            .any(|c| c.trim_start_matches('/').eq_ignore_ascii_case(&word))
            && !ctx.installed.contains(&h.name)
            && !ctx.dismissed.contains(&h.name)
            && !ctx.offered.contains(&h.name)
    })
}

/// The suggested commands of every plugin that is neither installed nor dismissed, built-in names
/// left out: `(hint, command)`, each command once. Typing one starts the offer, so clients list them
/// next to the installed commands. Listing is not offering: `offered` does not apply.
pub fn installable<'a>(hints: &'a [Hint], ctx: &SuggestCtx) -> Vec<(&'a Hint, String)> {
    let mut out: Vec<(&Hint, String)> = Vec::new();
    for h in hints {
        if ctx.installed.contains(&h.name) || ctx.dismissed.contains(&h.name) {
            continue;
        }
        for c in &h.suggest.commands {
            let c = c.trim_start_matches('/').to_lowercase();
            if !c.is_empty() && !ctx.builtin.contains(&c) && !out.iter().any(|(_, x)| *x == c) {
                out.push((h, c));
            }
        }
    }
    out
}

/// The one-line offer text.
pub fn offer_line(command: &str, plugin: &str) -> String {
    format!("/{command} comes from the \"{plugin}\" plugin (not installed). Install it? [y/N]")
}

/// Headless hint (stderr), printed for an unknown-but-suggested command.
pub fn headless_hint(command: &str, plugin: &str) -> String {
    format!("hint: /{command} is provided by the \"{plugin}\" plugin: pipishrimp plugin install {plugin}")
}

/// Remember "no" for `plugin` in `plugins.toml` (`[suggestions] dismissed`). Idempotent.
pub fn dismiss(paths: &Paths, plugin: &str) -> anyhow::Result<()> {
    if !valid_plugin_name(plugin) {
        anyhow::bail!("invalid plugin name '{plugin}'");
    }
    let _state_lock = crate::state::lock_state(paths)?;
    let mut st = load_state(paths)?;
    if !st.suggestions.dismissed.iter().any(|d| d == plugin) {
        st.suggestions.dismissed.push(plugin.to_string());
        st.suggestions.dismissed.sort();
        save_state(paths, &st)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PluginState;

    #[test]
    fn embedded_table_is_valid_and_covers_the_published_plugins() {
        let h = embedded();
        let names: Vec<&str> = h.iter().map(|h| h.name.as_str()).collect();
        for n in ["docs-skills", "browser", "chrome"] {
            assert!(names.contains(&n), "{names:?}");
        }
        assert!(h.len() <= 8, "keep the list short");
        let docs = h.iter().find(|h| h.name == "docs-skills").unwrap();
        assert_eq!(docs.suggest.commands, ["review"]);
        // the raw JSON also parses as a registry-style `suggest` per entry
        let v: serde_json::Value = serde_json::from_str(EMBEDDED).unwrap();
        assert_eq!(v["schema"], 1);
    }

    #[test]
    fn every_hint_is_a_published_plugin_that_provides_its_commands() {
        // Offering a plugin the default registry does not have, or a command it does not provide,
        // would end in a failed install or "did not become available".
        let index = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../packaging/plugin-registry/index.json");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(index).unwrap()).unwrap();
        for h in embedded() {
            let entry = v["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == h.name.as_str())
                .unwrap_or_else(|| panic!("{} is not in the registry", h.name));
            let provides = &entry["versions"][0]["provides"]["commands"];
            for c in &h.suggest.commands {
                assert!(
                    provides.as_array().unwrap().iter().any(|p| p == c.as_str()),
                    "{} does not provide /{c}",
                    h.name
                );
            }
        }
    }

    #[test]
    fn installable_lists_what_typing_would_offer() {
        let hints = embedded();
        let mut ctx = SuggestCtx {
            builtin: ["review"].map(String::from).into(),
            ..Default::default()
        };
        let names = |ctx: &SuggestCtx| {
            installable(hints, ctx)
                .into_iter()
                .map(|(h, c)| format!("{}:{c}", h.name))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&ctx), ["browser:browse", "chrome:chrome"]);
        ctx.builtin.clear();
        ctx.installed.insert("browser".into());
        ctx.dismissed.insert("chrome".into());
        ctx.offered.insert("docs-skills".into());
        assert_eq!(names(&ctx), ["docs-skills:review"]);
    }

    #[test]
    fn matching_rules() {
        let hints = embedded();
        let mut ctx = SuggestCtx {
            builtin: ["orchestrate", "agents"].map(String::from).into(),
            ..Default::default()
        };
        let m = |s: &str, ctx: &SuggestCtx| match_command(s, hints, ctx).map(|h| h.name.as_str());
        assert_eq!(m("/review the auth module", &ctx), Some("docs-skills"));
        assert_eq!(m("/REVIEW x", &ctx), Some("docs-skills"));
        assert_eq!(m("  /review", &ctx), Some("docs-skills"));
        assert_eq!(m("/browse example.com", &ctx), Some("browser"));
        assert_eq!(m("review the auth module", &ctx), None, "needs a slash");
        assert_eq!(m("/reviews", &ctx), None, "exact command only");
        assert_eq!(m("/unknown", &ctx), None);
        assert_eq!(m("/", &ctx), None);
        assert_eq!(
            m("/docs-skills:review", &ctx),
            None,
            "qualified names are not suggested"
        );
        // built-ins are never unknown
        ctx.builtin.insert("browse".into());
        assert_eq!(m("/browse example.com", &ctx), None);
        ctx.builtin.clear();
        assert_eq!(m("/chrome my inbox", &ctx), Some("chrome"));
        // installed, dismissed, offered: silent
        ctx.installed.insert("docs-skills".into());
        assert_eq!(m("/review", &ctx), None);
        ctx.installed.clear();
        ctx.dismissed.insert("docs-skills".into());
        assert_eq!(m("/review", &ctx), None);
        ctx.dismissed.clear();
        ctx.offered.insert("docs-skills".into());
        assert_eq!(m("/review", &ctx), None);
    }

    #[test]
    fn dismissal_persists_additively() {
        let t = tempfile::tempdir().unwrap();
        let p = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        // pre-existing state is preserved
        let mut st = crate::state::StateFile::default();
        st.plugins.insert(
            "a".into(),
            PluginState {
                enabled: true,
                version: "1.0.0".into(),
                env: Default::default(),
            },
        );
        save_state(&p, &st).unwrap();
        dismiss(&p, "docs-skills").unwrap();
        dismiss(&p, "docs-skills").unwrap();
        dismiss(&p, "browser").unwrap();
        let text = std::fs::read_to_string(p.state_file()).unwrap();
        assert!(
            text.contains("[suggestions]") && text.contains("dismissed"),
            "{text}"
        );
        let back = load_state(&p).unwrap();
        assert_eq!(back.suggestions.dismissed, ["browser", "docs-skills"]);
        assert!(back.plugins.contains_key("a"));
        let ctx = SuggestCtx::from_state(&p);
        assert!(ctx.dismissed.contains("docs-skills") && ctx.installed.contains("a"));
        assert_eq!(match_command("/review", embedded(), &ctx), None);
        assert!(dismiss(&p, "../x").is_err());
        // a phase-1 state file (no [suggestions]) still loads, and writes no empty table
        std::fs::write(
            p.state_file(),
            "[plugins.a]\nenabled = true\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        assert!(load_state(&p).unwrap().suggestions.dismissed.is_empty());
        save_state(&p, &load_state(&p).unwrap()).unwrap();
        assert!(!std::fs::read_to_string(p.state_file())
            .unwrap()
            .contains("suggestions"));
    }

    #[test]
    fn texts() {
        assert_eq!(
            offer_line("review", "docs-skills"),
            "/review comes from the \"docs-skills\" plugin (not installed). Install it? [y/N]"
        );
        assert_eq!(
            headless_hint("review", "docs-skills"),
            "hint: /review is provided by the \"docs-skills\" plugin: pipishrimp plugin install docs-skills"
        );
    }
}
