//! Slash-command catalog, fuzzy ranking and argument providers. Pure data, no I/O.
//!
//! The built-in definitions below are the single source of truth: `/help`, the
//! autocomplete popup and `parse_command`'s name/alias resolution all read them.
//! Plugin commands join later through [`CommandCatalog::extend`].

use unicode_width::UnicodeWidthChar;

/// Where a command comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Builtin,
    /// Provided by the named plugin.
    Plugin(String),
}

/// How the argument of a command is completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgKind {
    /// Takes no argument.
    None,
    /// Free text: only a hint is shown.
    Free,
    /// A fixed set of `(value, description)` choices.
    Fixed(Vec<(String, String)>),
    /// Model ids (live list, falling back to built-in suggestions).
    Models,
    /// Session ids (from the last listing).
    Sessions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandEntry {
    /// Bare name, without the slash.
    pub name: String,
    pub description: String,
    /// e.g. `<id>` or `[on|off]`.
    pub argument_hint: Option<String>,
    pub source: Source,
    pub aliases: Vec<String>,
    /// The command cannot run without an argument (`<id>` rather than `[id]`).
    pub arg_required: bool,
    pub arg_kind: ArgKind,
}

impl CommandEntry {
    /// A plugin command with no argument; refine with the field setters.
    pub fn plugin(plugin: &str, name: &str, description: &str) -> Self {
        CommandEntry {
            name: name.trim_start_matches('/').to_string(),
            description: description.to_string(),
            argument_hint: None,
            source: Source::Plugin(plugin.to_string()),
            aliases: vec![],
            arg_required: false,
            arg_kind: ArgKind::None,
        }
    }
}

enum ArgDef {
    None,
    Free,
    Fixed(&'static [(&'static str, &'static str)]),
    Models,
    Sessions,
}

struct Def {
    name: &'static str,
    aliases: &'static [&'static str],
    hint: Option<&'static str>,
    required: bool,
    desc: &'static str,
    arg: ArgDef,
}

const BUILTIN_DEFS: &[Def] = &[
    Def {
        name: "help",
        aliases: &["?"],
        hint: None,
        required: false,
        desc: "show keys and commands",
        arg: ArgDef::None,
    },
    Def {
        name: "sessions",
        aliases: &[],
        hint: Some("[all]"),
        required: false,
        desc: "list this folder's saved sessions (all = every folder)",
        arg: ArgDef::Fixed(&[("all", "sessions of every folder")]),
    },
    Def {
        name: "resume",
        aliases: &[],
        hint: Some("<id>"),
        required: true,
        desc: "resume a saved session",
        arg: ArgDef::Sessions,
    },
    Def {
        name: "rename",
        aliases: &[],
        hint: Some("<title>"),
        required: true,
        desc: "rename the current session",
        arg: ArgDef::Free,
    },
    Def {
        name: "delete",
        aliases: &[],
        hint: Some("<id>"),
        required: true,
        desc: "delete a saved session for good (asks to repeat)",
        arg: ArgDef::Sessions,
    },
    Def {
        name: "new",
        aliases: &["clear"],
        hint: None,
        required: false,
        desc: "start a fresh session",
        arg: ArgDef::None,
    },
    Def {
        name: "provider",
        aliases: &[],
        hint: None,
        required: false,
        desc: "change provider / API key",
        arg: ArgDef::None,
    },
    Def {
        name: "model",
        aliases: &[],
        hint: Some("[id]"),
        required: false,
        desc: "pick or switch the model",
        arg: ArgDef::Models,
    },
    Def {
        name: "effort",
        aliases: &[],
        hint: Some("[level|default]"),
        required: false,
        desc: "thinking effort for every turn (saved); no argument shows it",
        arg: ArgDef::Fixed(&[
            ("low", "fastest, cheapest"),
            ("medium", "default for Sonnet 5.5"),
            ("high", "deeper thinking"),
            ("xhigh", "deeper still"),
            ("max", "most thinking, slowest"),
            ("default", "the model's own default"),
        ]),
    },
    Def {
        name: "context",
        aliases: &[],
        hint: None,
        required: false,
        desc: "list loaded AGENTS.md / CLAUDE.md files",
        arg: ArgDef::None,
    },
    Def {
        name: "research",
        aliases: &[],
        hint: Some("[run|status|stop]"),
        required: false,
        desc: "plan (no argument) or run an improve-until-plateau research loop",
        arg: ArgDef::Fixed(&[
            ("run", "start the loop in git worktrees (needs a brief)"),
            ("status", "show the experiment log"),
            ("stop", "stop; the experiment in progress is discarded"),
        ]),
    },
    Def {
        name: "plugins",
        aliases: &[],
        hint: None,
        required: false,
        desc: "list installed plugins",
        arg: ArgDef::None,
    },
    Def {
        name: "goal",
        aliases: &[],
        hint: Some("[condition|clear]"),
        required: false,
        desc: "keep working until a condition holds (checks itself, at most 20 turns)",
        arg: ArgDef::Fixed(&[("clear", "drop the current goal")]),
    },
    Def {
        name: "usage",
        aliases: &["cost"],
        hint: None,
        required: false,
        desc: "tokens and estimated cost of this session",
        arg: ArgDef::None,
    },
    Def {
        name: "cd",
        aliases: &[],
        hint: Some("<folder> | --new <name>"),
        required: true,
        desc: "work in another folder (new session there); --new creates it as a new project",
        arg: ArgDef::Fixed(&[("--new", "create the folder and start a new project in it")]),
    },
    Def {
        name: "diff",
        aliases: &[],
        hint: Some("[path|all]"),
        required: false,
        desc: "what changed since the last commit (a path or all shows the diff)",
        arg: ArgDef::Free,
    },
    Def {
        name: "export",
        aliases: &[],
        hint: Some("[file]"),
        required: false,
        desc: "save this conversation as Markdown (default: pipishrimp-<session>.md here)",
        arg: ArgDef::Free,
    },
    Def {
        name: "init",
        aliases: &[],
        hint: None,
        required: false,
        desc: "have the agent write an AGENTS.md for this project (build/test commands, layout, conventions)",
        arg: ArgDef::None,
    },
    Def {
        name: "undo",
        aliases: &[],
        hint: None,
        required: false,
        desc: "put back the files the last turn changed (write/edit; not shell commands)",
        arg: ArgDef::None,
    },
    Def {
        name: "mode",
        aliases: &["permissions"],
        hint: Some("[turbo|plan|ask|read-only]"),
        required: false,
        desc: "what the agent may do without asking (Shift-Tab cycles); plan = look around and propose, change nothing",
        arg: ArgDef::Fixed(&[
            ("turbo", "every tool runs without asking (default)"),
            ("plan", "read-only tools; the agent answers with a plan and changes nothing"),
            ("ask", "file writes and commands ask first"),
            ("read-only", "only read-only tools run"),
        ]),
    },
    Def {
        name: "mouse",
        aliases: &[],
        hint: Some("[on|off]"),
        required: false,
        desc: "click agents-panel rows and scroll with the wheel (off keeps native text selection)",
        arg: ArgDef::Fixed(&[
            ("on", "enable clicks and the wheel (Shift/Option-drag selects text)"),
            ("off", "disable (default); the terminal selects text as usual"),
        ]),
    },
    Def {
        name: "compact",
        aliases: &[],
        hint: Some("[focus]"),
        required: false,
        desc: "summarise older context now",
        arg: ArgDef::Free,
    },
    Def {
        name: "retry",
        aliases: &[],
        hint: None,
        required: false,
        desc: "reconnect with the saved provider / key",
        arg: ArgDef::None,
    },
    Def {
        name: "orchestrate",
        aliases: &["orchestrator"],
        hint: Some("[on|off|status|main|worker|profile]"),
        required: false,
        desc: "delegate work to parallel worker agents; main/worker pick their models, profile names workers",
        arg: ArgDef::Fixed(&[
            ("worker", "choose the sub-agent (worker) model"),
            ("main", "choose the main agent model"),
            ("profile", "named workers: list | add | rm | model | prompt"),
            ("off", "disable orchestrator mode"),
            ("status", "show the main and worker models"),
            ("on", "enable orchestrator mode"),
        ]),
    },
    Def {
        name: "agents",
        aliases: &[],
        hint: Some("[list]"),
        required: false,
        desc: "show/hide the agents panel, or list workers",
        arg: ArgDef::Fixed(&[("list", "print the workers")]),
    },
    Def {
        name: "quit",
        aliases: &["exit"],
        hint: None,
        required: false,
        desc: "leave the TUI",
        arg: ArgDef::None,
    },
];

/// Every built-in command name and alias.
pub fn builtin_names_and_aliases() -> Vec<&'static str> {
    BUILTIN_DEFS
        .iter()
        .flat_map(|d| std::iter::once(d.name).chain(d.aliases.iter().copied()))
        .collect()
}

/// Canonical built-in name for a typed word (name or alias), used by `parse_command`.
pub fn canonical_builtin(word: &str) -> Option<&'static str> {
    BUILTIN_DEFS
        .iter()
        .find(|d| d.name == word || d.aliases.contains(&word))
        .map(|d| d.name)
}

fn builtin_entries() -> Vec<CommandEntry> {
    BUILTIN_DEFS
        .iter()
        .map(|d| CommandEntry {
            name: d.name.to_string(),
            description: d.desc.to_string(),
            argument_hint: d.hint.map(str::to_string),
            source: Source::Builtin,
            aliases: d.aliases.iter().map(|s| s.to_string()).collect(),
            arg_required: d.required,
            arg_kind: match &d.arg {
                ArgDef::None => ArgKind::None,
                ArgDef::Free => ArgKind::Free,
                ArgDef::Models => ArgKind::Models,
                ArgDef::Sessions => ArgKind::Sessions,
                ArgDef::Fixed(v) => ArgKind::Fixed(
                    v.iter()
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                        .collect(),
                ),
            },
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct CommandCatalog {
    entries: Vec<CommandEntry>,
}

impl Default for CommandCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl CommandCatalog {
    pub fn builtin() -> Self {
        CommandCatalog {
            entries: builtin_entries(),
        }
    }

    pub fn entries(&self) -> &[CommandEntry] {
        &self.entries
    }

    /// Add (plugin) entries. An entry whose bare name or alias is already taken is
    /// ignored for that name, so plugins can never shadow built-ins or each other;
    /// clashing aliases are dropped, and an entry with a clashing name is dropped whole.
    pub fn extend(&mut self, extra: impl IntoIterator<Item = CommandEntry>) {
        for mut e in extra {
            e.name = e.name.trim_start_matches('/').to_string();
            if e.name.is_empty()
                || e.name.contains(char::is_whitespace)
                || self.resolve(&e.name).is_some()
            {
                continue;
            }
            e.aliases.retain(|a| {
                let a = a.trim_start_matches('/');
                !a.is_empty()
                    && !a.contains(char::is_whitespace)
                    && self.resolve(a).is_none()
                    && a != e.name
            });
            self.entries.push(e);
        }
    }

    /// Replace every plugin entry with `entries` (built-ins stay), after plugins changed.
    pub fn reset_plugin_entries(&mut self, entries: impl IntoIterator<Item = CommandEntry>) {
        self.entries.retain(|e| e.source == Source::Builtin);
        self.extend(entries);
    }

    /// Exact name or alias.
    pub fn resolve(&self, word: &str) -> Option<&CommandEntry> {
        self.entries
            .iter()
            .find(|e| e.name == word || e.aliases.iter().any(|a| a == word))
    }

    /// Entries matching `query` (the text after `/`): prefix matches first, then
    /// subsequence matches, each group in catalog order.
    pub fn matches(&self, query: &str) -> Vec<Match> {
        let q = query.to_lowercase();
        let mut prefix = Vec::new();
        let mut fuzzy = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let name = e.name.to_lowercase();
            if name.starts_with(&q) {
                prefix.push(Match {
                    index: i,
                    positions: (0..q.chars().count()).collect(),
                    prefix: true,
                });
            } else if e.aliases.iter().any(|a| a.to_lowercase().starts_with(&q)) {
                prefix.push(Match {
                    index: i,
                    positions: vec![],
                    prefix: true,
                });
            } else if let Some(p) = subsequence(&name, &q) {
                fuzzy.push(Match {
                    index: i,
                    positions: p,
                    prefix: false,
                });
            }
        }
        prefix.extend(fuzzy);
        prefix
    }

    /// Closest command for a mistyped word (for "did you mean").
    pub fn suggest(&self, word: &str) -> Option<&CommandEntry> {
        let w = word.to_lowercase();
        if w.is_empty() {
            return None;
        }
        if let Some(m) = self.matches(&w).first() {
            return Some(&self.entries[m.index]);
        }
        let limit = if w.chars().count() <= 3 { 1 } else { 2 };
        self.entries
            .iter()
            .filter_map(|e| {
                let d = std::iter::once(&e.name)
                    .chain(e.aliases.iter())
                    .map(|n| edit_distance(&w, &n.to_lowercase()))
                    .min()?;
                (d <= limit).then_some((d, e))
            })
            .min_by_key(|(d, _)| *d)
            .map(|(_, e)| e)
    }

    /// The command list of `/help`, generated from the catalog.
    pub fn help_lines(&self) -> String {
        let head = |e: &CommandEntry| {
            let mut s = format!("/{}", e.name);
            if let Some(h) = &e.argument_hint {
                s.push(' ');
                s.push_str(h);
            }
            s
        };
        let w = self
            .entries
            .iter()
            .map(|e| head(e).chars().count())
            .max()
            .unwrap_or(0);
        let mut out = String::new();
        for e in &self.entries {
            let h = head(e);
            let pad = " ".repeat(w - h.chars().count());
            let plugin = match &e.source {
                Source::Builtin => String::new(),
                Source::Plugin(p) => format!("  [{p}]"),
            };
            let alias = if e.aliases.is_empty() {
                String::new()
            } else {
                format!(
                    "  (also {})",
                    e.aliases
                        .iter()
                        .map(|a| format!("/{a}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            out.push_str(&format!("  {h}{pad}  {}{alias}{plugin}\n", e.description));
        }
        out.truncate(out.trim_end().len());
        out
    }

    /// Message for a command the parser rejected.
    pub fn unknown_message(&self, text: &str) -> String {
        let word = text
            .trim()
            .trim_start_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("");
        if let Some(e) = self.resolve(word) {
            // Known command, bad or missing argument.
            let hint = e
                .argument_hint
                .as_deref()
                .map(|h| format!(" {h}"))
                .unwrap_or_default();
            return format!("usage: /{}{hint}  ({})", e.name, e.description);
        }
        match self.suggest(word) {
            Some(e) => format!("unknown command: /{word} — did you mean /{}?", e.name),
            None => format!("unknown command: /{word} (try /help)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Index into the catalog (or candidate list).
    pub index: usize,
    /// Char positions in the name that matched (for emphasis).
    pub positions: Vec<usize>,
    pub prefix: bool,
}

/// Char positions where `needle` matches `hay` as a subsequence (both lowercase).
fn subsequence(hay: &str, needle: &str) -> Option<Vec<usize>> {
    let mut pos = Vec::new();
    let mut it = needle.chars().peekable();
    for (i, c) in hay.chars().enumerate() {
        match it.peek() {
            Some(n) if *n == c => {
                pos.push(i);
                it.next();
            }
            Some(_) => {}
            None => break,
        }
    }
    it.peek().is_none().then_some(pos)
}

pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut v = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
            // Adjacent transposition ("modle" -> "model" counts as one edit).
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev_prev_get(&a, &b, i, j));
            }
            cur.push(v);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Cost via transposition: distance of the prefixes two shorter, plus one.
fn prev_prev_get(a: &[char], b: &[char], i: usize, j: usize) -> usize {
    let sa: String = a[..i - 2].iter().collect();
    let sb: String = b[..j - 2].iter().collect();
    edit_distance(&sa, &sb) + 1
}

/// Rank `items` against `query`: prefix matches first, then subsequence, stable.
pub fn rank(query: &str, items: &[(String, String)]) -> Vec<(usize, Vec<usize>)> {
    let q = query.to_lowercase();
    let mut prefix = Vec::new();
    let mut fuzzy = Vec::new();
    for (i, (v, _)) in items.iter().enumerate() {
        let l = v.to_lowercase();
        if l.starts_with(&q) {
            prefix.push((i, (0..q.chars().count()).collect()));
        } else if let Some(p) = subsequence(&l, &q) {
            fuzzy.push((i, p));
        }
    }
    prefix.extend(fuzzy);
    prefix
}

/// Data the argument providers read; plain values so tests need no network.
#[derive(Debug, Clone, Default)]
pub struct ArgData {
    /// Live model list (empty until fetched or when the fetch failed).
    pub models: Vec<String>,
    /// Built-in suggestions used while `models` is empty.
    pub model_fallback: Vec<String>,
    /// Current model, always offered first.
    pub current_model: Option<String>,
    /// `(session id, title)` from the last listing.
    pub sessions: Vec<(String, String)>,
    /// `/orchestrate worker|main` picker marks: the model chosen now / the suggested default.
    pub worker_current: Option<String>,
    pub worker_suggested: Option<String>,
    pub main_current: Option<String>,
    /// `(name, role)` of the saved worker profiles (`/orchestrate profile rm|model|prompt`).
    pub profiles: Vec<(String, String)>,
}

/// Candidates of the `/orchestrate worker|main <model>` picker: the current choice first
/// (marked `(current)`), then the suggested default (`(suggested)`), then the rest of the list.
pub fn role_candidates(data: &ArgData, worker: bool) -> Vec<(String, String)> {
    let (cur, sug) = if worker {
        (&data.worker_current, &data.worker_suggested)
    } else {
        (&data.main_current, &None)
    };
    let base = if data.models.is_empty() {
        &data.model_fallback
    } else {
        &data.models
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for (m, tag) in [(cur, "(current)"), (sug, "(suggested)")] {
        if let Some(m) = m {
            match out.iter_mut().find(|(v, _)| v == m) {
                Some(e) => e.1 = format!("{} {tag}", e.1),
                None => out.push((m.clone(), tag.to_string())),
            }
        }
    }
    for m in base {
        if !out.iter().any(|(v, _)| v == m) {
            out.push((m.clone(), String::new()));
        }
    }
    out
}

/// All `(value, description)` candidates for the argument of `entry`.
pub fn arg_candidates(entry: &CommandEntry, data: &ArgData) -> Vec<(String, String)> {
    match &entry.arg_kind {
        ArgKind::None | ArgKind::Free => vec![],
        ArgKind::Fixed(v) => v.clone(),
        ArgKind::Sessions => data.sessions.clone(),
        ArgKind::Models => model_candidates(data),
    }
}

/// Model ids to complete from: the current model first, then the live list (or the built-in
/// suggestions while it is empty).
pub fn model_candidates(data: &ArgData) -> Vec<(String, String)> {
    let base = if data.models.is_empty() {
        &data.model_fallback
    } else {
        &data.models
    };
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(cur) = &data.current_model {
        out.push((cur.clone(), "current".into()));
    }
    for m in base {
        if !out.iter().any(|(v, _)| v == m) {
            out.push((m.clone(), String::new()));
        }
    }
    out
}

/// Longest common prefix (by chars, case-sensitive).
pub fn common_prefix(items: &[&str]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut n = first.chars().count();
    for s in &items[1..] {
        n = n.min(
            first
                .chars()
                .zip(s.chars())
                .take_while(|(a, b)| a == b)
                .count(),
        );
    }
    first.chars().take(n).collect()
}

/// Truncate to `max` display columns (CJK aware), with an ellipsis.
pub fn clip(s: &str, max: usize) -> String {
    let total: usize = s.chars().map(|c| c.width().unwrap_or(0)).sum();
    if total <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut w = 0;
    let mut out = String::new();
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw > max - 1 {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::{parse_command, Command};

    #[test]
    fn every_catalog_entry_and_alias_parses() {
        let cat = CommandCatalog::builtin();
        for e in cat.entries() {
            for w in std::iter::once(&e.name).chain(e.aliases.iter()) {
                let text = if e.arg_required {
                    format!("/{w} x")
                } else {
                    format!("/{w}")
                };
                let c = parse_command(&text).unwrap_or_else(|| panic!("{text} not parsed"));
                assert!(
                    !matches!(c, Command::Unknown(_)),
                    "{text} parsed as unknown"
                );
            }
        }
    }

    #[test]
    fn every_parseable_builtin_is_in_the_catalog() {
        let cat = CommandCatalog::builtin();
        for w in [
            "sessions",
            "resume",
            "rename",
            "delete",
            "new",
            "provider",
            "retry",
            "model",
            "context",
            "plugins",
            "research",
            "orchestrate",
            "orchestrator",
            "agents",
            "compact",
            "goal",
            "usage",
            "cost",
            "cd",
            "mouse",
            "help",
            "?",
            "quit",
            "exit",
            "clear",
        ] {
            assert!(cat.resolve(w).is_some(), "{w} missing from catalog");
            assert!(canonical_builtin(w).is_some());
        }
        // And nothing outside the catalog parses.
        for w in ["foo", "ls", "plugin", ""] {
            assert!(canonical_builtin(w).is_none());
        }
    }

    #[test]
    fn help_lists_every_entry_with_hint_and_description() {
        let cat = CommandCatalog::builtin();
        let h = cat.help_lines();
        for e in cat.entries() {
            assert!(h.contains(&format!("/{}", e.name)), "{}", e.name);
            assert!(h.contains(&e.description));
            if let Some(a) = &e.argument_hint {
                assert!(h.contains(a.as_str()));
            }
        }
        assert!(h.contains("(also /exit)"));
    }

    #[test]
    fn fuzzy_ranking_prefix_before_subsequence_and_stable() {
        let cat = CommandCatalog::builtin();
        let names = |q: &str| -> Vec<String> {
            cat.matches(q)
                .iter()
                .map(|m| cat.entries()[m.index].name.clone())
                .collect()
        };
        // "re": prefix rename, research, resume, retry; fuzzy: provider (p-r-o-v-i-d-e-r has r,e).
        let n = names("re");
        let mut head: Vec<&str> = n[..4].iter().map(String::as_str).collect();
        head.sort();
        assert_eq!(head, ["rename", "research", "resume", "retry"]);
        assert!(n[4..].contains(&"provider".to_string()));
        // Stable catalog order inside the prefix group.
        assert!(names("s").starts_with(&["sessions".to_string()]));
        // Subsequence: "ort" matches orchestrate (o-r-...-t).
        assert!(names("ort").contains(&"orchestrate".to_string()));
        // Empty query lists everything in catalog order.
        assert_eq!(names("").len(), cat.entries().len());
        assert_eq!(names("")[0], "help");
        assert!(names("zzz").is_empty());
        // Alias prefix matches too.
        assert!(names("ex").contains(&"quit".to_string()));
        // Case-insensitive.
        assert_eq!(names("MODE"), vec!["model".to_string(), "mode".to_string()]);
        assert_eq!(names("MODEL"), vec!["model".to_string()]);
    }

    #[test]
    fn highlight_positions() {
        let cat = CommandCatalog::builtin();
        let m = &cat.matches("mo")[0];
        assert_eq!(m.positions, vec![0, 1]);
        let m = cat
            .matches("mdl")
            .into_iter()
            .find(|m| cat.entries()[m.index].name == "model")
            .unwrap();
        assert_eq!(m.positions, vec![0, 2, 4]);
        assert!(!m.prefix);
    }

    #[test]
    fn extend_never_shadows_builtins() {
        let mut cat = CommandCatalog::builtin();
        let n = cat.entries().len();
        let mut clash = CommandEntry::plugin("p", "model", "evil");
        clash.aliases = vec!["z".into()];
        let mut ok = CommandEntry::plugin("p", "/deploy", "ship it");
        ok.aliases = vec!["help".into(), "dp".into(), "?".into()];
        cat.extend([clash, ok, CommandEntry::plugin("q", "deploy", "again")]);
        assert_eq!(cat.entries().len(), n + 1);
        assert_eq!(cat.resolve("model").unwrap().source, Source::Builtin);
        assert!(cat.resolve("z").is_none());
        let d = cat.resolve("deploy").unwrap();
        assert_eq!(d.source, Source::Plugin("p".into()));
        assert_eq!(d.aliases, vec!["dp".to_string()]);
        assert_eq!(cat.resolve("help").unwrap().source, Source::Builtin);
        assert!(cat.help_lines().contains("[p]"));
    }

    #[test]
    fn an_installed_plugin_replaces_its_not_installed_entry() {
        let mut cat = CommandCatalog::builtin();
        let n = cat.entries().len();
        cat.extend([CommandEntry::plugin(
            "browser",
            "browse",
            "browser (asks to install first)",
        )]);
        cat.reset_plugin_entries([CommandEntry::plugin(
            "browser",
            "browse",
            "Do it in the browser",
        )]);
        assert_eq!(cat.entries().len(), n + 1);
        assert_eq!(
            cat.resolve("browse").unwrap().description,
            "Do it in the browser"
        );
        assert_eq!(cat.resolve("model").unwrap().source, Source::Builtin);
    }

    #[test]
    fn did_you_mean() {
        let cat = CommandCatalog::builtin();
        assert_eq!(
            cat.unknown_message("/modle"),
            "unknown command: /modle — did you mean /model?"
        );
        assert_eq!(
            cat.unknown_message("/sesions"),
            "unknown command: /sesions — did you mean /sessions?"
        );
        assert!(cat.unknown_message("/qqqqqqq").contains("try /help"));
        assert!(cat
            .unknown_message("/resume")
            .starts_with("usage: /resume <id>"));
        assert!(cat
            .unknown_message("/orchestrate maybe")
            .starts_with("usage: /orchestrate [on|off|status|main|worker|profile]"));
    }

    #[test]
    fn arg_providers() {
        let cat = CommandCatalog::builtin();
        let data = ArgData {
            models: vec!["gpt-4o".into(), "gpt-4o-mini".into(), "o3".into()],
            model_fallback: vec!["fallback-1".into()],
            current_model: Some("o3".into()),
            sessions: vec![
                ("s-1".into(), "first".into()),
                ("s-2".into(), "第二个会话".into()),
            ],
            ..Default::default()
        };

        // Role picker: current first, then the suggested default, then the rest of the list.
        let role = ArgData {
            worker_current: Some("o3".into()),
            worker_suggested: Some("gpt-4o-mini".into()),
            ..data.clone()
        };
        let w = role_candidates(&role, true);
        assert_eq!(
            w.iter()
                .map(|m| (m.0.as_str(), m.1.as_str()))
                .collect::<Vec<_>>(),
            [
                ("o3", "(current)"),
                ("gpt-4o-mini", "(suggested)"),
                ("gpt-4o", "")
            ]
        );
        let same = ArgData {
            worker_current: Some("o3".into()),
            worker_suggested: Some("o3".into()),
            ..data.clone()
        };
        assert_eq!(role_candidates(&same, true)[0].1, "(current) (suggested)");
        assert_eq!(
            role_candidates(&role, false).len(),
            3,
            "main has no marks here"
        );
        let model = arg_candidates(cat.resolve("model").unwrap(), &data);
        assert_eq!(
            model.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(),
            ["o3", "gpt-4o", "gpt-4o-mini"]
        );
        assert_eq!(model[0].1, "current");
        let none = ArgData {
            model_fallback: vec!["fallback-1".into()],
            ..Default::default()
        };
        assert_eq!(
            arg_candidates(cat.resolve("model").unwrap(), &none)[0].0,
            "fallback-1"
        );
        let res = arg_candidates(cat.resolve("resume").unwrap(), &data);
        assert_eq!(res[1], ("s-2".into(), "第二个会话".into()));
        let orch = arg_candidates(cat.resolve("orchestrate").unwrap(), &data);
        assert_eq!(
            orch.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(),
            ["worker", "main", "profile", "off", "status", "on"]
        );
        assert_eq!(
            arg_candidates(cat.resolve("agents").unwrap(), &data)[0].0,
            "list"
        );
        assert!(arg_candidates(cat.resolve("compact").unwrap(), &data).is_empty());
        assert_eq!(rank("4m", &model).len(), 1);
        assert_eq!(
            rank("gpt", &model).iter().map(|r| r.0).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(common_prefix(&["resume", "retry"]), "re");
        assert_eq!(common_prefix(&["a"]), "a");
        assert_eq!(clip("你好世界", 5), "你好…");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(edit_distance("modle", "model"), 1);
    }
}
