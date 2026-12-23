//! Loading enabled plugins: skills, commands, warnings. Never aborts the CLI.

use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::frontmatter;
use crate::manifest::{valid_skill_name, Manifest};
use crate::mcp::McpServerEntry;
use crate::package::{sha256_tree, sha256_tree_without_junk};
use crate::state::{load_lock, load_state, Paths};
use crate::template::expand_template;
use crate::tool_provider::ToolProviderEntry;
use crate::{truthy, DISABLE_ENV, MAX_PROMPT_FILE_BYTES};

/// Cap for what `load_skill` returns.
pub const MAX_SKILL_BODY_BYTES: usize = 64 * 1024;
const MAX_DESCRIPTION_CHARS: usize = 300;

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// `None`: derive from the environment (`PIPISHRIMP_CONFIG_DIR`, `PIPI_SHRIMP_DATA_DIR`).
    pub paths: Option<Paths>,
    /// Running CLI version for `[compat]` checks.
    pub cli_version: String,
    /// Built-in slash command names (without `/`) that plugins may not use.
    pub reserved_commands: Vec<String>,
    /// Value of `{{workdir}}` in command templates.
    pub workdir: Option<PathBuf>,
    /// `--no-plugins`. `PIPISHRIMP_NO_PLUGINS=1` is honoured as well.
    pub disabled: bool,
}

impl LoadOptions {
    pub fn new(cli_version: impl Into<String>, reserved_commands: Vec<String>) -> Self {
        Self {
            paths: None,
            cli_version: cli_version.into(),
            reserved_commands,
            workdir: std::env::current_dir().ok(),
            disabled: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// Package directory is gone.
    Missing,
    /// Files differ from `plugins.lock` (or the tree is not a valid package).
    Checksum,
    /// `plugin.toml` or a declared file is invalid.
    Invalid,
    /// `[compat]` does not match this pipishrimp.
    Compat,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub kind: ProblemKind,
    pub message: String,
}

/// One installed plugin as seen by `list` / `info` / `doctor`.
#[derive(Debug, Clone)]
pub struct PluginStatus {
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub linked: bool,
    pub source: String,
    /// The package checksum in `plugins.lock` (empty without an entry): changes when a
    /// reinstall of the same version changed the files.
    pub sha256: String,
    pub dir: PathBuf,
    pub manifest: Option<Manifest>,
    pub problem: Option<Problem>,
    /// The user's `plugin env` settings.
    pub env: std::collections::BTreeMap<String, String>,
}

/// Evaluate every installed plugin (enabled or not). Errors only when the state
/// file itself is unreadable.
pub fn inspect_all(paths: &Paths, cli_version: &str) -> Result<Vec<PluginStatus>> {
    let state = load_state(paths)?;
    // A corrupt lock file makes every plugin fail its checksum; the message says why.
    let lock = load_lock(paths);
    let mut out = Vec::new();
    for (name, st) in &state.plugins {
        let dir = paths.version_dir(name, &st.version);
        let entry = lock
            .as_ref()
            .ok()
            .and_then(|l| l.find(name, &st.version))
            .cloned();
        let mut s = PluginStatus {
            name: name.clone(),
            version: st.version.clone(),
            enabled: st.enabled,
            linked: entry.as_ref().is_some_and(|e| e.linked),
            source: entry.as_ref().map(|e| e.source.clone()).unwrap_or_default(),
            sha256: entry.as_ref().map(|e| e.sha256.clone()).unwrap_or_default(),
            dir: dir.clone(),
            manifest: None,
            problem: None,
            env: st.env.clone(),
        };
        let problem = |kind, message: String| Some(Problem { kind, message });
        s.problem = if !dir.exists() {
            problem(
                ProblemKind::Missing,
                format!("package directory {} is missing", dir.display()),
            )
        } else {
            match (&entry, &lock) {
                (_, Err(e)) => problem(ProblemKind::Checksum, e.to_string()),
                (None, _) => problem(ProblemKind::Checksum, "no entry in plugins.lock".into()),
                // Without the Finder's files first; the whole tree for a lock written when they
                // were still hashed.
                (Some(e), _) if !e.linked => match sha256_tree_without_junk(&dir).and_then(|h| {
                    if h == e.sha256 {
                        Ok(h)
                    } else {
                        sha256_tree(&dir)
                    }
                }) {
                    Ok(h) if h == e.sha256 => None,
                    Ok(_) => problem(
                        ProblemKind::Checksum,
                        "files changed since install (checksum mismatch with plugins.lock)".into(),
                    ),
                    Err(err) => problem(
                        ProblemKind::Checksum,
                        format!("package tree is not valid: {err}"),
                    ),
                },
                _ => None,
            }
        };
        if s.problem.is_none() {
            match Manifest::load(&dir) {
                Err(e) => s.problem = problem(ProblemKind::Invalid, format!("{e:#}")),
                Ok(m) => {
                    if m.plugin.name != *name || m.plugin.version != st.version {
                        s.problem = problem(
                            ProblemKind::Invalid,
                            format!(
                                "manifest says {} {}, expected {name} {}",
                                m.plugin.name, m.plugin.version, st.version
                            ),
                        );
                    } else if let Err(e) = m.check_compat(cli_version) {
                        s.problem = problem(ProblemKind::Compat, e.to_string());
                    } else if let Err(e) = m.validate_files(&dir) {
                        s.problem = problem(ProblemKind::Invalid, format!("{e:#}"));
                    }
                    s.manifest = Some(m);
                }
            }
        }
        out.push(s);
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginSkill {
    pub name: String,
    pub description: String,
    /// Absolute path of the SKILL.md.
    pub path: PathBuf,
    pub plugin: String,
}

/// `plugin` of a command from `.pipishrimp/commands/` in the working folder.
pub const LOCAL_PROJECT: &str = "project";
/// `plugin` of a command from the commands folder in the config dir.
pub const LOCAL_USER: &str = "user";

fn valid_local_name(n: &str) -> bool {
    let mut chars = n.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.len() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginCommand {
    /// Name as typed after `/`.
    pub name: String,
    /// `plugin:name`, always unambiguous.
    pub qualified_name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub template: String,
    pub plugin: String,
    /// Another enabled plugin defines the same name: only `/plugin:name` works.
    pub ambiguous: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExpandedCommand {
    pub name: String,
    pub qualified_name: String,
    pub plugin: String,
    /// Text to send to the model instead of the typed input.
    pub prompt: String,
    /// `command: /review (plugin docs-skills)` for the one-line stderr notice.
    pub notice: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SkillBody {
    pub name: String,
    pub plugin: String,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedPlugin {
    pub name: String,
    pub version: String,
    pub provides: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    plugins: Vec<LoadedPlugin>,
    commands: Vec<PluginCommand>,
    skills: Vec<PluginSkill>,
    mcp_servers: Vec<McpServerEntry>,
    tool_providers: Vec<ToolProviderEntry>,
    warnings: Vec<String>,
    disabled: bool,
    workdir: String,
}

fn read_head(path: &Path, max: u64) -> Option<String> {
    let mut buf = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(max)
        .read_to_end(&mut buf)
        .ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    s = s.replace('\u{fffd}', "");
    Some(s)
}

fn first_line_description(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && *l != "---")
        .unwrap_or("")
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect()
}

fn one_line(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect()
}

impl PluginRegistry {
    /// Empty registry (plugins off).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Load enabled plugins. Reads `plugins.toml`, then per plugin only the
    /// manifest, SKILL.md headers and command files. Problems become
    /// [`warnings`](Self::warnings); a plugin with a problem contributes nothing.
    pub fn load(opts: LoadOptions) -> PluginRegistry {
        let mut reg = PluginRegistry {
            workdir: opts
                .workdir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ..Default::default()
        };
        if opts.disabled || truthy(std::env::var(DISABLE_ENV).ok().as_deref()) {
            reg.disabled = true;
            return reg;
        }
        let paths = opts.paths.clone().or_else(Paths::from_env);
        if let Some(paths) = &paths {
            reg.load_installed(paths, &opts);
        }
        reg.add_local_commands(
            paths.as_ref().map(|p| p.config_dir.join("commands")),
            opts.workdir
                .as_ref()
                .map(|w| w.join(".pipishrimp").join("commands")),
            &opts,
        );
        reg.mark_ambiguous();
        reg
    }

    fn load_installed(&mut self, paths: &Paths, opts: &LoadOptions) {
        // Cheap exit for the common case: nothing installed.
        if !paths.state_file().exists() {
            return;
        }
        let statuses = match inspect_all(paths, &opts.cli_version) {
            Ok(s) => s,
            Err(e) => {
                self.warnings.push(format!("plugins disabled: {e}"));
                return;
            }
        };
        for st in statuses.into_iter().filter(|s| s.enabled) {
            if let Some(p) = &st.problem {
                self.warnings.push(format!(
                    "plugin {} {} skipped: {}",
                    st.name, st.version, p.message
                ));
                continue;
            }
            let Some(m) = &st.manifest else { continue };
            if st.name == LOCAL_PROJECT || st.name == LOCAL_USER {
                self.warnings.push(format!(
                    "plugin {} skipped: the name is reserved for command files",
                    st.name
                ));
                continue;
            }
            self.add_plugin(&st, m, opts);
        }
    }

    /// Slash commands from plain Markdown files, no plugin needed: `<config>/commands/*.md`
    /// (yours, every project) and `.pipishrimp/commands/*.md` in the working folder (the
    /// project's). The file name is the command (`review.md` is `/review`); optional frontmatter
    /// `description` and `argument-hint`; the body is the prompt, with `$ARGUMENTS` or `{{args}}`
    /// replaced by what follows the command. A project command wins over a personal one of the
    /// same name. They are prompt text only: nothing in them is run.
    fn add_local_commands(
        &mut self,
        user_dir: Option<PathBuf>,
        project_dir: Option<PathBuf>,
        opts: &LoadOptions,
    ) {
        let mut project_names = Vec::new();
        for (dir, source) in [(project_dir, LOCAL_PROJECT), (user_dir, LOCAL_USER)] {
            let Some(dir) = dir else { continue };
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "md") && p.is_file())
                .collect();
            files.sort();
            for path in files {
                let Some(name) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                if !valid_local_name(&name) {
                    self.warnings.push(format!(
                        "command file {} skipped: use lowercase letters, digits, - and _ in the name",
                        path.display()
                    ));
                    continue;
                }
                if opts.reserved_commands.iter().any(|r| r == &name) {
                    self.warnings.push(format!(
                        "command /{name} in {} skipped (it would shadow a built-in command)",
                        path.display()
                    ));
                    continue;
                }
                if source == LOCAL_USER && project_names.contains(&name) {
                    continue; // the project's own /name wins
                }
                let Some(text) = read_head(&path, MAX_PROMPT_FILE_BYTES) else {
                    self.warnings
                        .push(format!("cannot read command file {}", path.display()));
                    continue;
                };
                let (fm, body) = frontmatter::parse(&text);
                let description = match fm.get("description").filter(|d| !d.is_empty()) {
                    Some(d) => one_line(d),
                    None => first_line_description(body),
                };
                let argument_hint = fm
                    .get("argument-hint")
                    .or_else(|| fm.get("argument_hint"))
                    .filter(|h| !h.is_empty())
                    .map(|h| one_line(h));
                if source == LOCAL_PROJECT {
                    project_names.push(name.clone());
                }
                self.commands.push(PluginCommand {
                    qualified_name: format!("{source}:{name}"),
                    name,
                    description,
                    argument_hint,
                    template: body
                        .trim_start_matches('\n')
                        .replace("$ARGUMENTS", "{{args}}"),
                    plugin: source.to_string(),
                    ambiguous: false,
                });
            }
        }
    }

    fn add_plugin(&mut self, st: &PluginStatus, m: &Manifest, opts: &LoadOptions) {
        let plugin = st.name.clone();
        let mut skill_names: Vec<String> = Vec::new();
        for decl in &m.skills {
            let dir = st.dir.join(&decl.path);
            let md = dir.join("SKILL.md");
            let Some(head) = read_head(&md, 16 * 1024) else {
                self.warnings.push(format!(
                    "plugin {plugin}: cannot read {}/SKILL.md",
                    decl.path
                ));
                continue;
            };
            let (fm, body) = frontmatter::parse(&head);
            let dir_name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let name = fm
                .get("name")
                .cloned()
                .filter(|n| !n.is_empty())
                .unwrap_or(dir_name);
            if !valid_skill_name(&name) {
                self.warnings.push(format!(
                    "plugin {plugin}: skill '{name}' skipped (invalid name)"
                ));
                continue;
            }
            if skill_names.contains(&name) {
                self.warnings
                    .push(format!("plugin {plugin}: duplicate skill '{name}' skipped"));
                continue;
            }
            let description = match fm.get("description").filter(|d| !d.is_empty()) {
                Some(d) => one_line(d),
                None => first_line_description(body),
            };
            skill_names.push(name.clone());
            self.skills.push(PluginSkill {
                name,
                description,
                path: md,
                plugin: plugin.clone(),
            });
        }
        let mut n_cmds = 0;
        for decl in &m.commands {
            if opts.reserved_commands.iter().any(|r| r == &decl.name) {
                self.warnings.push(format!(
                    "plugin {plugin}: command /{} skipped (it would shadow a built-in command)",
                    decl.name
                ));
                continue;
            }
            let path = st.dir.join(&decl.file);
            let Some(text) = read_head(&path, MAX_PROMPT_FILE_BYTES) else {
                self.warnings
                    .push(format!("plugin {plugin}: cannot read {}", decl.file));
                continue;
            };
            let (fm, body) = frontmatter::parse(&text);
            let description = match fm.get("description").filter(|d| !d.is_empty()) {
                Some(d) => one_line(d),
                None => first_line_description(body),
            };
            let argument_hint = fm
                .get("argument-hint")
                .or_else(|| fm.get("argument_hint"))
                .filter(|h| !h.is_empty())
                .map(|h| one_line(h));
            n_cmds += 1;
            self.commands.push(PluginCommand {
                name: decl.name.clone(),
                qualified_name: format!("{plugin}:{}", decl.name),
                description,
                argument_hint,
                template: body.trim_start_matches('\n').to_string(),
                plugin: plugin.clone(),
                ambiguous: false,
            });
        }
        let n = |k: usize, w: &str| format!("{k} {w}{}", if k == 1 { "" } else { "s" });
        let mut parts = Vec::new();
        if !skill_names.is_empty() {
            parts.push(n(skill_names.len(), "skill"));
        }
        if n_cmds > 0 {
            parts.push(n(n_cmds, "command"));
        }
        // `plugin env` settings, for the names the manifest lists only.
        let user_env: BTreeMap<String, String> = st
            .env
            .iter()
            .filter(|(k, _)| m.permissions.env.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !m.mcp_servers.is_empty() {
            parts.push(n(m.mcp_servers.len(), "MCP server"));
            self.mcp_servers
                .extend(m.mcp_servers.iter().map(|d| McpServerEntry {
                    plugin: plugin.clone(),
                    version: st.version.clone(),
                    root: st.dir.clone(),
                    sha256: st.sha256.clone(),
                    decl: d.clone(),
                    permissions_env: m.permissions.env.clone(),
                    user_env: user_env.clone(),
                    has_skills: !m.skills.is_empty(),
                }));
        }
        if !m.tool_providers.is_empty() {
            parts.push(n(m.tool_providers.len(), "tool provider"));
            self.tool_providers
                .extend(m.tool_providers.iter().map(|d| ToolProviderEntry {
                    plugin: plugin.clone(),
                    version: st.version.clone(),
                    root: st.dir.clone(),
                    sha256: st.sha256.clone(),
                    decl: d.clone(),
                    permissions_env: m.permissions.env.clone(),
                    user_env: user_env.clone(),
                }));
        }
        self.plugins.push(LoadedPlugin {
            name: plugin,
            version: st.version.clone(),
            provides: parts.join(", "),
            root: st.dir.clone(),
        });
    }

    fn mark_ambiguous(&mut self) {
        let mut count: BTreeMap<String, usize> = BTreeMap::new();
        for c in &self.commands {
            *count.entry(c.name.clone()).or_default() += 1;
        }
        for c in &mut self.commands {
            c.ambiguous = count[&c.name] > 1;
        }
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
    pub fn plugins(&self) -> &[LoadedPlugin] {
        &self.plugins
    }
    pub fn commands(&self) -> &[PluginCommand] {
        &self.commands
    }
    pub fn skills(&self) -> &[PluginSkill] {
        &self.skills
    }
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
    /// MCP servers of enabled plugins that passed the checksum and manifest checks.
    pub fn mcp_servers(&self) -> &[McpServerEntry] {
        &self.mcp_servers
    }
    /// Tool providers of enabled plugins that passed the checksum and manifest checks.
    pub fn tool_providers(&self) -> &[ToolProviderEntry] {
        &self.tool_providers
    }

    /// Command names defined by more than one plugin, with the qualified forms.
    pub fn ambiguous_commands(&self) -> Vec<(String, Vec<String>)> {
        let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for c in self.commands.iter().filter(|c| c.ambiguous) {
            m.entry(c.name.clone())
                .or_default()
                .push(c.qualified_name.clone());
        }
        m.into_iter().collect()
    }

    /// One line: `2 plugins, 3 skills, 1 command` (or `no plugins`).
    pub fn summary(&self) -> String {
        if self.disabled {
            return "plugins are disabled (--no-plugins / PIPISHRIMP_NO_PLUGINS)".into();
        }
        if self.plugins.is_empty() {
            return "no plugins".into();
        }
        let n = |k: usize, w: &str| format!("{k} {w}{}", if k == 1 { "" } else { "s" });
        format!(
            "{}, {}, {}",
            n(self.plugins.len(), "plugin"),
            n(self.skills.len(), "skill"),
            n(self.commands.len(), "command")
        )
    }

    /// Parse `/name args` or `/plugin:name args`. `None` when the input is not
    /// a known (and unambiguous) plugin command: send it as plain text then.
    pub fn expand_command(&self, input: &str) -> Option<ExpandedCommand> {
        let rest = input.trim_start().strip_prefix('/')?;
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (token, args) = (&rest[..end], rest[end..].trim());
        if token.is_empty() {
            return None;
        }
        let cmd = if let Some((plugin, name)) = token.split_once(':') {
            self.commands
                .iter()
                .find(|c| c.plugin == plugin && c.name == name)?
        } else {
            let mut it = self.commands.iter().filter(|c| c.name == token);
            let first = it.next()?;
            if it.next().is_some() {
                return None;
            }
            first
        };
        Some(ExpandedCommand {
            name: cmd.name.clone(),
            qualified_name: cmd.qualified_name.clone(),
            plugin: cmd.plugin.clone(),
            prompt: expand_template(&cmd.template, args, &self.workdir),
            notice: match cmd.plugin.as_str() {
                LOCAL_PROJECT => format!(
                    "command: /{} (.pipishrimp/commands/{}.md)",
                    cmd.name, cmd.name
                ),
                LOCAL_USER => format!(
                    "command: /{} (your commands folder, {}.md)",
                    cmd.name, cmd.name
                ),
                p => format!("command: /{} (plugin {p})", cmd.name),
            },
        })
    }

    /// Name shown in the available-skills list: bare when unique, else qualified.
    pub fn skill_display_name(&self, s: &PluginSkill) -> String {
        if self.skills.iter().filter(|o| o.name == s.name).count() > 1 {
            format!("{}:{}", s.plugin, s.name)
        } else {
            s.name.clone()
        }
    }

    /// The SKILL.md body (frontmatter removed) of an enabled plugin skill, by
    /// `name` or `plugin:name`. Takes no path: only skills this registry loaded
    /// can be read, and the file is re-checked to still live inside its plugin.
    pub fn read_skill(&self, query: &str) -> Result<SkillBody, String> {
        let query = query.trim();
        let available = || {
            if self.skills.is_empty() {
                "no plugin skills are available".to_string()
            } else {
                let names: Vec<String> = self
                    .skills
                    .iter()
                    .map(|s| self.skill_display_name(s))
                    .collect();
                format!("available skills: {}", names.join(", "))
            }
        };
        let matches: Vec<&PluginSkill> = match query.split_once(':') {
            Some((p, n)) => self
                .skills
                .iter()
                .filter(|s| s.plugin == p && s.name == n)
                .collect(),
            None => self.skills.iter().filter(|s| s.name == query).collect(),
        };
        let skill = match matches.as_slice() {
            [] => return Err(format!("unknown skill '{query}'; {}", available())),
            [one] => *one,
            many => {
                let q: Vec<String> = many
                    .iter()
                    .map(|s| format!("{}:{}", s.plugin, s.name))
                    .collect();
                return Err(format!(
                    "skill name '{query}' is ambiguous; use one of: {}",
                    q.join(", ")
                ));
            }
        };
        let root = self
            .plugins
            .iter()
            .find(|p| p.name == skill.plugin)
            .map(|p| p.root.clone())
            .ok_or_else(|| "plugin root missing".to_string())?;
        let (canon_root, canon_file) =
            match (fs::canonicalize(&root), fs::canonicalize(&skill.path)) {
                (Ok(r), Ok(f)) => (r, f),
                _ => return Err(format!("skill '{query}' is no longer readable")),
            };
        if !canon_file.starts_with(&canon_root) {
            return Err(format!("skill '{query}' resolves outside its plugin"));
        }
        let text = read_head(&canon_file, MAX_PROMPT_FILE_BYTES)
            .ok_or_else(|| format!("skill '{query}' is no longer readable"))?;
        let (_, body) = frontmatter::parse(&text);
        let mut body = body.trim().to_string();
        let truncated = body.len() > MAX_SKILL_BODY_BYTES;
        if truncated {
            let mut cut = MAX_SKILL_BODY_BYTES;
            while !body.is_char_boundary(cut) {
                cut -= 1;
            }
            body.truncate(cut);
        }
        Ok(SkillBody {
            name: skill.name.clone(),
            plugin: skill.plugin.clone(),
            body,
            truncated,
        })
    }
}
