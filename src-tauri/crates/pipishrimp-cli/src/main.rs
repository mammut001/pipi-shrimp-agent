use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use pipishrimp_cli::client::Client;
use pipishrimp_cli::cmds;
use pipishrimp_cli::headless::{run_headless, RunOptions, EXIT_FAILED, EXIT_OK, EXIT_USAGE};
use pipishrimp_cli::launcher::default_launcher;
use pipishrimp_cli::onboarding::resolve::{resolve, Overrides, ResolveError};
use pipishrimp_cli::onboarding::{config, providers, secrets, state};
use pipishrimp_cli::tui;
use pipishrimp_protocol::PermissionMode;

const HELP_EXAMPLES: &str = "\
Examples:
  pipishrimp relay \"<task>\"      long task: pipishrimp relay - < task.md
  pipishrimp                         open the interactive chat (first run walks you through setup)
  pipishrimp -c                      continue this folder's latest chat (also: /sessions, /resume <id>)
  pipishrimp login                   choose a provider and save its API key
  pipishrimp login --provider groq   jump straight to the key step for one provider
  pipishrimp run \"add a --version flag\" --accept \"cargo test\"
  pipishrimp run \"make the flaky tests stable\" --goal \"npm test passes 3 times in a row\"
                                     run a task headless; exit code 0 only if the command passes
  pipishrimp run \"summarize README.md\" --quiet > summary.txt
  pipishrimp run -c \"now add tests for it\"   continue this folder's last session
  git diff | pipishrimp run \"review this change\"   piped input is attached as context
  pipishrimp run \"fix the bug\" --json | jq .type
  pipishrimp config show             show provider, model, base URL and whether a key is stored
  pipishrimp models                  list available models (newest first)
  pipishrimp config set model <id>   switch model (e.g. after one is retired)
  pipishrimp run \"audit the repo\" --orchestrate --worker-model <cheap-model>
                                     delegate to parallel worker agents on a cheaper model
  pipishrimp config set orchestrator on     persist orchestrator mode (also /orchestrate in the chat)
  pipishrimp config set worker-model explore <id>   worker model per role (or `default`)
  pipishrimp research run            improve-until-plateau loop in git worktrees (plan it with /research in the chat)
  pipishrimp context                 list the AGENTS.md / CLAUDE.md files the agent would load here
  pipishrimp plugin search [term]    browse the plugin registry (fetched only by plugin commands)
  pipishrimp plugin install docs-skills   install from the registry (or ./my-plugin from a directory); asks first, --yes skips
  pipishrimp plugin update --check   show which installed plugins have a newer version
  pipishrimp plugin list             installed plugins; also: info|enable|disable|remove|update|refresh|pack
  pipishrimp run \"/review the auth module\"   run a plugin slash command headless (--no-plugins disables)
  pipishrimp mcp add github --pass-env GITHUB_TOKEN -- npx -y @modelcontextprotocol/server-github
                                     use an MCP server (installed as a plugin)
  pipishrimp doctor                  check config, keychain, provider reachability and storage
  pipishrimp logout --provider groq  forget a saved key
  pipishrimp completions zsh         print tab completion for bash, zsh, fish, elvish or powershell

Exit codes for `run`: 0 ok/accepted, 1 failed/rejected, 2 usage error.
Set PIPISHRIMP_VERBOSE=1 to see engine diagnostics on stderr.";

const RELAY_HELP_HEADER: &str = "\
Start:   pipishrimp relay \"<task>\"      long task: pipishrimp relay - < task.md
Then:    pipishrimp relay-wait <id>     until it prints a result
Better:  add --accept '<command that passes only when the task is done>'
Note:    exit 0 of a detached start means \"started\", not finished (use relay-wait for the verdict)";

/// `pipishrimp --version`: the version, then the commit and target it was built from.
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\ncommit: ",
    env!("PIPISHRIMP_GIT_SHA"),
    "\ntarget: ",
    env!("PIPISHRIMP_BUILD_TARGET"),
    "\nhomepage: https://github.com/mammut001/pipi-shrimp-agent"
);

#[derive(Parser)]
#[command(
    name = "pipishrimp",
    version,
    long_version = LONG_VERSION,
    about = "pipishrimp agent CLI: chat with a coding agent in your terminal, or run tasks headless",
    after_help = HELP_EXAMPLES
)]
struct Cli {
    /// Do not load AGENTS.md / CLAUDE.md project context (also PIPISHRIMP_NO_CONTEXT_FILES=1)
    #[arg(long, global = true)]
    no_context_files: bool,
    /// Do not load plugins (skills, slash commands) for this run (also PIPISHRIMP_NO_PLUGINS=1)
    #[arg(long, global = true)]
    no_plugins: bool,
    /// Never use the network for plugins: registry index from the cache only (also PIPISHRIMP_OFFLINE=1)
    #[arg(long, global = true)]
    offline: bool,
    /// Continue this folder's most recent chat session instead of starting a new one
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Copy, ValueEnum)]
enum PermissionModeArg {
    Ask,
    Deny,
    AllowReadOnly,
    AllowAll,
}

impl From<PermissionModeArg> for PermissionMode {
    fn from(m: PermissionModeArg) -> Self {
        match m {
            PermissionModeArg::Ask => PermissionMode::Ask,
            PermissionModeArg::Deny => PermissionMode::Deny,
            PermissionModeArg::AllowReadOnly => PermissionMode::AllowReadOnly,
            PermissionModeArg::AllowAll => PermissionMode::AllowAll,
        }
    }
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print provider, model, base URL and whether an API key is stored (never the key)
    Show,
    /// Print the active provider as JSON for GUI clients (INCLUDES the API key; stdout only)
    Export,
    /// Change a non-secret setting
    Set {
        #[command(subcommand)]
        field: SetCmd,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
enum SetCmd {
    /// Turn orchestrator mode (parallel worker agents on cheaper models) on or off
    Orchestrator {
        #[arg(value_enum)]
        state: OnOff,
    },
    /// Model for worker agents: `<explore|code|review|general|default> <model>` (`none` clears it)
    WorkerModel { role: String, model: String },
    /// Set the model id (checked against the provider's live list; warns, never blocks)
    Model { id: String },
    /// Set the provider id (resets the saved model and base URL)
    Provider { id: String },
}

#[derive(Subcommand)]
enum ResearchCmd {
    /// Create `.pipishrimp/research/brief.json` to fill in (or plan it in the chat with /research)
    Init {
        /// Repository (default: current directory)
        dir: Option<std::path::PathBuf>,
    },
    /// Run experiments until the metric plateaus; each in its own worktree, your checkout untouched
    Run {
        dir: Option<std::path::PathBuf>,
        /// Override the brief's plateau patience
        #[arg(long)]
        patience: Option<u32>,
        /// Override the brief's experiment cap
        #[arg(long)]
        max_experiments: Option<u32>,
        /// Model for the experiment agents (a cheaper model keeps long runs affordable)
        #[arg(long)]
        model: Option<String>,
    },
    /// Show the experiment log
    Status { dir: Option<std::path::PathBuf> },
}

#[derive(Subcommand)]
enum PluginCmd {
    /// Install a plugin: `<name>[@version]` from the registry, or a local directory (always
    /// shows what it provides and asks first)
    Install {
        /// Registry name (`docs-skills`, `docs-skills@1.0.0`) or a directory containing plugin.toml
        source: String,
        /// Symlink the directory instead of copying it (development only)
        #[arg(long)]
        link: bool,
        /// Skip the confirmation question (the summary is still printed)
        #[arg(short, long)]
        yes: bool,
        /// Overwrite an installed copy of the same version
        #[arg(long)]
        force: bool,
    },
    /// List installed plugins
    List,
    /// The enabled plugins' slash commands as JSON (for GUI clients)
    #[command(hide = true)]
    Commands,
    /// Expand `/command args` as the chat would and print `{prompt, notice}` as JSON (for GUI
    /// clients); exit code 1 when the input is not a plugin command
    #[command(hide = true)]
    Expand { input: String },
    /// Show one plugin's manifest, status and declared permissions
    Info { name: String },
    /// Enable an installed plugin
    Enable { name: String },
    /// Disable a plugin without removing it
    Disable { name: String },
    /// Show or set the variables a plugin reads (`plugin env browser PLAYWRIGHT_MCP_BROWSER=msedge`);
    /// only names its manifest lists, used from the next message on
    Env {
        name: String,
        /// `KEY=VALUE` to set
        settings: Vec<String>,
        /// Remove a setting (the plugin then reads the variable from your environment again)
        #[arg(long)]
        unset: Vec<String>,
    },
    /// Delete a plugin's files and state entry
    Remove { name: String },
    /// Search the registry (name, description, keywords)
    Search { term: Option<String> },
    /// Update installed registry plugins (asks only when the declared permissions changed)
    Update {
        /// Only this plugin
        name: Option<String>,
        /// Only print what would be updated
        #[arg(long)]
        check: bool,
        /// Skip the permission-change question (the diff is still printed)
        #[arg(short, long)]
        yes: bool,
    },
    /// Fetch the registry index now and update the local cache
    Refresh,
    /// Validate a plugin directory and write a deterministic .tar.gz plus its registry entry
    Pack {
        /// Directory containing plugin.toml
        dir: std::path::PathBuf,
        /// Output directory (default: current directory)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Prefix for the entry's url (default: the bare file name)
        #[arg(long)]
        base_url: Option<String>,
        /// Also merge the entry into this index.json (created when missing)
        #[arg(long)]
        index: Option<std::path::PathBuf>,
        /// Embed an existing minisign signature (`<archive>.minisig`) in the index entry
        #[arg(long)]
        signature: Option<std::path::PathBuf>,
    },
    /// Manage the minisign public keys whose signatures you trust
    Trust {
        #[command(subcommand)]
        action: TrustCmd,
    },
}

#[derive(Subcommand)]
enum TrustCmd {
    /// Trust a public key: `<id> <base64-key | path of a minisign .pub file>`
    Add {
        id: String,
        key: String,
        /// Free-form note shown in `trust list`
        #[arg(long)]
        comment: Option<String>,
    },
    /// List trusted keys (ids, fingerprints and comments only)
    List,
    /// Stop trusting a key from config.toml
    Remove { id: String },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Add (or replace) an MCP server, installed as a one-server plugin named <NAME>
    Add {
        /// Name for the server (lowercase letters, digits, -); its tools are <NAME>__mcp__<tool>
        name: String,
        /// `-e KEY=VALUE`: a variable for the server (stored in its plugin.toml)
        #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// A variable passed through from your environment (for tokens and keys)
        #[arg(long = "pass-env", value_name = "KEY")]
        pass_env: Vec<String>,
        /// Seconds one tool call may take (1-300)
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// The server's command and arguments, after `--`
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand)]
enum PricingCmd {
    /// Which price table is in use and how old it is
    Status,
    /// Fetch the current model prices (public catalog, no key needed) and save them
    Update,
    /// Print the price table in use as JSON (`{_meta, models: {id: {in, out, ...}}}`, USD per
    /// million tokens). Used by the desktop app for its cost estimates.
    Export,
}

#[derive(Subcommand)]
enum SkillAction {
    /// Install the skill to ~/.claude/skills (and ~/.agents/skills if ~/.agents, ~/.codex or ~/.cursor exists)
    Install {
        /// Install only into this skills directory
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// Replace an existing file even if it was not installed by pipishrimp
        #[arg(long)]
        force: bool,
    },
    /// Print the skill text
    Show,
}

#[derive(Subcommand)]
enum Command {
    /// Run a task headless and exit (exit code reflects acceptance result)
    Run {
        /// The task; `-` reads it from stdin. Piped input with a task is attached to it as
        /// context (`git diff | pipishrimp run "review this"`).
        prompt: String,
        /// Print each event as one JSON line on stdout, then one `{"type":"result",...}` record
        #[arg(long)]
        json: bool,
        /// Continue this folder's most recent session (its conversation is the context)
        #[arg(short = 'c', long = "continue", conflicts_with = "session")]
        continue_session: bool,
        /// Continue this session (an id from `/sessions` or a `--json` result's sessionId)
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Run in this folder instead of the current one (like `git -C`)
        #[arg(short = 'C', long = "cd", value_name = "DIR")]
        cd: Option<std::path::PathBuf>,
        /// An image to send with the task (png, jpg, gif, webp; repeatable)
        #[arg(long = "image", value_name = "FILE")]
        images: Vec<std::path::PathBuf>,
        /// Extra instructions added to the system prompt for this run
        #[arg(long, value_name = "TEXT")]
        append_system_prompt: Option<String>,
        /// Do not attach piped stdin to the task (for `while read` loops and wrappers that leave
        /// stdin open; also PIPISHRIMP_NO_STDIN=1)
        #[arg(long)]
        no_stdin: bool,
        /// Command that must pass for the run to count as accepted (repeatable)
        #[arg(long = "accept", value_name = "CMD")]
        accept: Vec<String>,
        /// Seconds each --accept command may take before it is stopped (default 120)
        #[arg(long, value_name = "SECS", requires = "accept",
              value_parser = clap::value_parser!(u64).range(1..=86400))]
        accept_timeout: Option<u64>,
        #[arg(long, value_enum, default_value = "allow-all")]
        permission_mode: PermissionModeArg,
        /// Provider id (see `pipishrimp login`); overrides saved config
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Thinking effort of adaptive-thinking Claude models (overrides config `effort`;
        /// unset: PIPISHRIMP_EFFORT, then the model's default - medium for Sonnet 5.5)
        #[arg(long, value_name = "LEVEL",
              value_parser = ["low", "medium", "high", "xhigh", "max"])]
        effort: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        /// No progress notes on stderr (only the answer on stdout; errors still print)
        #[arg(short, long, conflicts_with = "verbose")]
        quiet: bool,
        /// Also show status updates, tool results and engine diagnostics on stderr
        #[arg(short, long)]
        verbose: bool,
        /// Orchestrator mode: the model delegates to parallel worker agents (also on when
        /// `config set orchestrator on` was run)
        #[arg(long)]
        orchestrate: bool,
        /// Model for the worker agents of this run (needs --orchestrate)
        #[arg(long, value_name = "MODEL", requires = "orchestrate")]
        worker_model: Option<String>,
        /// Most tool-using model rounds before the run is stopped (default 50)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=1000))]
        max_rounds: Option<u32>,
        /// Keep going until this condition holds (the agent checks it itself and reports; at
        /// most 20 turns). Combine with --accept for a hard command gate.
        #[arg(long, value_name = "CONDITION")]
        goal: Option<String>,
    },
    /// Choose a provider and store its API key
    Login {
        /// Jump straight to the API key step for this provider id
        #[arg(long)]
        provider: Option<String>,
    },
    /// Delete the saved API key (and config entry) for a provider
    Logout {
        /// Provider id; defaults to the configured provider
        #[arg(long)]
        provider: Option<String>,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Show settings (`config show`); with no subcommand, same as `login`
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// List the provider's available models (newest first, `*` = configured)
    Models {
        /// Provider id; defaults to the configured provider
        #[arg(long)]
        provider: Option<String>,
    },
    /// Check config, keychain, provider reachability and database location
    Doctor,
    /// Run a task through a chain of other coding agents, checking the result after each one
    #[command(before_help = RELAY_HELP_HEADER)]
    Relay {
        /// The task, or with `--resume`, what is still wrong or to change; `-` reads it from stdin
        prompt: Option<String>,
        /// Continue a previous relay run (run id, unique prefix, or `last`); add a text to say what is still wrong, also on an accepted or NOT CHECKED run
        #[arg(long, value_name = "RUN")]
        resume: Option<String>,
        /// Agents in order, e.g. `agy,cursor-agent` (see `pipishrimp agents`); `agent:model` picks that agent's model, e.g. `agy:gemini-helium-high,claude:claude-sonnet-5-5`
        #[arg(long, value_delimiter = ',')]
        chain: Option<Vec<String>>,
        /// A shell command that exits 0 when the work is right; run by pipishrimp after every stage (in the starting subdirectory, or the worktree root if missing there). relay commits the work before the check, so compare with `git diff --name-only $RELAY_BASE -- <paths>` (the run's base commit), not with HEAD or HEAD~1
        #[arg(long)]
        accept: Option<String>,
        /// Run --accept over ssh in a reusable worktree `<PATH>-relay-check` next to an existing git checkout on HOST (PATH is absolute or relative to the remote home)
        #[arg(long, value_name = "HOST:PATH")]
        accept_host: Option<String>,
        /// Seconds each run of --accept may take before it is stopped (default 600)
        #[arg(long, value_name = "SECS",
              value_parser = clap::value_parser!(u64).range(1..))]
        accept_timeout: Option<u64>,
        /// Seconds each agent may take (default 2400)
        #[arg(long, value_name = "SECS",
              value_parser = clap::value_parser!(u64).range(1..))]
        stage_timeout: Option<u64>,
        /// Give the same agent up to N more rounds when it ended normally, changed files, and --accept failed (0..=5; default 1 when relay picks the chain with --accept, else 0)
        #[arg(long, value_name = "N",
              value_parser = clap::value_parser!(u8).range(0..=5))]
        repair: Option<u8>,
        /// Stop an agent that has printed no event for this long and is not waiting for a command it started; 0 turns it off (default 600)
        #[arg(long)]
        idle_timeout: Option<u64>,
        /// Untracked paths of your checkout to link into the local worktree only (e.g. `node_modules,.venv`); the agent sees your real copy
        #[arg(long, value_delimiter = ',')]
        link: Option<Vec<String>>,
        /// When the chain ends without an accepted result and at least one agent ran out of usage with a known reset time, wait for the earliest reset (up to this long in total, e.g. `90m`, `6h`, or seconds; at most two waits) and resume that agent
        #[arg(
            long,
            value_name = "DURATION",
            value_parser = pipishrimp_cli::relay::parse_duration_arg
        )]
        wait_for_limit: Option<std::time::Duration>,
        /// After --accept passes, let this agent (`agent` or `agent:model`, as in --chain) read the change and send what it finds back; `none` turns it off on --resume
        #[arg(long, value_name = "AGENT[:MODEL]")]
        review: Option<String>,
        /// How often the findings of --review are sent back (0..=3, default 1)
        #[arg(long, value_name = "N",
              value_parser = clap::value_parser!(u8).range(0..=3))]
        review_rounds: Option<u8>,
        /// Start in the background and return once the run is under way (conflicts with --foreground)
        #[arg(long, conflicts_with = "foreground")]
        detach: bool,
        /// Stay attached until the run ends (conflicts with --detach)
        #[arg(long, conflicts_with = "detach")]
        foreground: bool,
        /// Internal marker passed to the detached child process
        #[arg(long, hide = true)]
        detached_child: bool,
    },
    /// Wait for a running `relay` and print the end of its output (returns within `--max` seconds)
    #[command(name = "relay-wait")]
    RelayWait {
        /// A run id, unique prefix, or `last`; omitted takes the only running relay of this repository, or the newest ended one from the last 24 hours
        run: Option<String>,
        /// Maximum seconds to wait before returning 4 (0 means no limit)
        #[arg(long, default_value_t = 100, value_name = "SECS")]
        max: u64,
    },
    /// Stop a running `relay` (its work is kept on its branch)
    #[command(name = "relay-stop")]
    RelayStop {
        /// A run id, unique prefix, or `last`; omitted takes the only running relay of this repository
        run: Option<String>,
    },
    /// Look at recorded `relay` runs: a list, or one run's stages and the end of its failed logs
    #[command(name = "relay-log")]
    RelayLog {
        /// A run id (or the start of one, or `last`); with none, list recent runs
        id: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Only runs of the current directory's repository
        #[arg(long, conflicts_with = "id")]
        here: bool,
    },
    /// What `relay` runs are doing right now
    #[command(name = "relay-status")]
    RelayStatus {
        /// A run id (or the start of one, or `last`); with none, every relay that is still running
        id: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Only runs of the current directory's repository
        #[arg(long, conflicts_with = "id")]
        here: bool,
    },
    /// Remove the worktrees and empty branches that old `relay` runs left (a preview unless `--yes`)
    #[command(name = "relay-clean")]
    RelayClean {
        /// One run (id, branch name or `last`), whatever its age
        run: Option<String>,
        /// Only runs older than this many days
        #[arg(long, default_value_t = 3, conflicts_with = "run")]
        days: u64,
        /// Do it (without this it only prints what it would do)
        #[arg(long)]
        yes: bool,
    },
    /// Install the Claude Code skill that teaches Claude to use `relay`
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// List the other coding-agent command lines installed here (claude, codex, agy, cursor-agent, ...)
    Agents {
        /// Also run `<tool> --version` on each (some tools update themselves when started)
        #[arg(long)]
        probe: bool,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// The price table behind the cost estimates (`update` fetches the public OpenRouter catalog)
    Pricing {
        #[command(subcommand)]
        action: PricingCmd,
    },
    /// List the project context files (AGENTS.md / CLAUDE.md) that would be loaded here
    Context {
        /// Print the system prompt a chat started here would send (context files and plugin
        /// skills; nothing when there is none) instead of the file list. Used by the desktop app.
        #[arg(long)]
        prompt: bool,
    },
    /// Install and manage plugins (skills and slash commands)
    Plugin {
        #[command(subcommand)]
        action: PluginCmd,
    },
    /// Autonomous improve-until-plateau loop in git worktrees (plan it with /research in the chat)
    Research {
        #[command(subcommand)]
        action: ResearchCmd,
    },
    /// Use an MCP server: `pipishrimp mcp add github -- npx -y @modelcontextprotocol/server-github`
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
    /// Print the man page (roff): `pipishrimp man | man -l -`
    Man,
    /// Print a shell completion script (`pipishrimp completions zsh > ~/.zfunc/_pipishrimp`)
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Serve the core protocol over stdio for GUI clients
    Serve,
    /// Hidden: the chat UI against a scripted fake orchestrator core (no model, no network)
    #[command(name = "__demo-orchestrator", hide = true)]
    DemoOrchestrator,
}

/// Shell commands the agent runs can call this binary as `pipishrimp` (a skill may tell the model
/// to run `pipishrimp plugin env ...`): the desktop app's copy is not on `PATH`, so its folder is
/// added at the end. Call before any thread starts.
fn own_dir_on_path() {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    else {
        return;
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<std::path::PathBuf> = std::env::split_paths(&path).collect();
    if dirs.contains(&dir) {
        return;
    }
    dirs.push(dir);
    if let Ok(joined) = std::env::join_paths(dirs) {
        std::env::set_var("PATH", joined);
    }
}

/// `pipishrimp "fix the bug"`: a whole task given where a subcommand belongs.
fn task_tip(e: &clap::Error) -> Option<String> {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    if e.kind() != ErrorKind::InvalidSubcommand {
        return None;
    }
    match e.get(ContextKind::InvalidSubcommand)? {
        ContextValue::String(s) if s.trim().contains(char::is_whitespace) => Some(format!(
            "tip: to run a task, use `pipishrimp run \"{s}\"`; for the chat, run `pipishrimp` with no arguments"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod task_tip_tests {
    use super::*;

    #[test]
    fn only_a_sentence_gets_the_run_tip() {
        let tip = |arg: &str| {
            Cli::try_parse_from(["pipishrimp", arg])
                .err()
                .and_then(|e| task_tip(&e))
        };
        assert!(tip("fix the bug")
            .unwrap()
            .contains("pipishrimp run \"fix the bug\""));
        assert_eq!(tip("docter"), None);
        assert_eq!(tip("--help"), None);
    }
}

/// Clap rejects the argv before `run` starts. A `run --json` script still gets one result
/// record for a bad flag combination or an invalid value. `--help` (exit 0) and plain `run`
/// print nothing extra on stdout.
fn finish_parse_error(e: &clap::Error) -> i32 {
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    finish_parse_error_with(&args, e, &mut std::io::stdout())
}

fn finish_parse_error_with(args: &[String], e: &clap::Error, out: &mut impl Write) -> i32 {
    let _ = e.print();
    if let Some(tip) = task_tip(e) {
        eprintln!("\n{tip}");
    }
    let code = e.exit_code();
    write_run_json_usage(args, code, &clap_usage_text(e), out);
    code
}

/// First paragraph of clap's message, without the `error:` prefix the other usage records omit.
fn clap_usage_text(e: &clap::Error) -> String {
    let rendered = e.to_string();
    let mut lines = Vec::new();
    for line in rendered.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        if t.starts_with("Usage:") || t.starts_with("For more information") {
            break;
        }
        lines.push(t.strip_prefix("error: ").unwrap_or(t).to_string());
    }
    if lines.is_empty() {
        "invalid arguments".into()
    } else {
        lines.join(" ")
    }
}

/// `pipishrimp run ... --json`, including when clap rejected the rest. Global flags may precede
/// `run`. Stops at `--`. `--json=false` does not count.
fn is_run_json(args: &[String]) -> bool {
    let mut saw_run = false;
    let mut json = false;
    for arg in args.iter().skip(1) {
        if arg == "--" {
            break;
        }
        if !saw_run {
            if arg == "run" {
                saw_run = true;
                continue;
            }
            if !arg.starts_with('-') {
                return false;
            }
        }
        if arg_enables_json(arg) {
            json = true;
        }
    }
    saw_run && json
}

fn arg_enables_json(arg: &str) -> bool {
    if arg == "--json" {
        return true;
    }
    let Some(v) = arg.strip_prefix("--json=") else {
        return false;
    };
    !matches!(v.to_ascii_lowercase().as_str(), "false" | "0" | "no")
}

fn write_run_json_usage(args: &[String], code: i32, message: &str, out: &mut impl Write) {
    if code == EXIT_USAGE && is_run_json(args) {
        pipishrimp_cli::headless::write_failure_record(out, code, message);
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => return ExitCode::from(finish_parse_error(&e) as u8),
    };
    // Engine startup chatter (database paths, migrations) would corrupt the TUI
    // and pollute `run` output. Set this before the runtime spawns any threads.
    let verbose = std::env::var("PIPISHRIMP_VERBOSE")
        .map(|v| v == "1")
        .unwrap_or(false)
        || matches!(cli.command, Some(Command::Run { verbose: true, .. }));
    if matches!(cli.command, Some(Command::DemoOrchestrator)) {
        pipishrimp_cli::demo::prepare_env();
    }
    if cli.offline {
        std::env::set_var(pipishrimp_plugins::fetch::ENV_OFFLINE, "1");
    }
    if cli.no_plugins {
        // Also reaches a child core (`PIPISHRIMP_CORE_CMD` / `serve`) through the environment.
        std::env::set_var(pipishrimp_plugins::DISABLE_ENV, "1");
    }
    if verbose {
        std::env::set_var("PIPISHRIMP_VERBOSE", "1");
    } else {
        std::env::set_var("PIPISHRIMP_QUIET", "1");
    }
    own_dir_on_path();
    // Before any thread, and for relay only: it works in worktrees of its own.
    if matches!(
        cli.command,
        Some(
            Command::Relay { .. }
                | Command::RelayLog { .. }
                | Command::RelayStatus { .. }
                | Command::RelayClean { .. }
                | Command::RelayWait { .. }
                | Command::RelayStop { .. }
        )
    ) {
        for var in pipishrimp_core::external::GIT_REPO_VARS {
            std::env::remove_var(var);
        }
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: could not start async runtime: {e}");
            return ExitCode::from(EXIT_FAILED as u8);
        }
    };
    let code = rt.block_on(real_main(cli));
    // External agents run on blocking threads, which dropping the runtime would wait for.
    pipishrimp_core::external::kill_live_groups();
    // Plugin processes (MCP servers) never outlive the CLI, even if a task held them open.
    pipishrimp_plugins::supervisor::shutdown_all();
    ExitCode::from(code as u8)
}

async fn real_main(cli: Cli) -> i32 {
    pipishrimp_cli::session::set_context_files_disabled(cli.no_context_files);
    match cli.command {
        None => {
            use std::io::IsTerminal;
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                eprintln!(
                    "interactive mode needs a terminal; use pipishrimp run with a task for scripts"
                );
                return EXIT_USAGE;
            }
            if cli.continue_session {
                tui::app::request_continue();
            }
            let version = env!("CARGO_PKG_VERSION");
            if let Some(n) = pipishrimp_cli::update_check::notice(version) {
                tui::app::set_startup_notice(n);
            }
            pipishrimp_cli::update_check::refresh_in_background(version);
            let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
            pipishrimp_cli::cost::use_chat_cache_ttl();
            report(async {
                let launcher = default_launcher()?;
                let registry = pipishrimp_cli::plugin_cmds::load_registry();
                let mut extra = pipishrimp_cli::plugin_cmds::tui_command_entries(&registry);
                extra.extend(pipishrimp_cli::plugin_cmds::tui_installable_entries());
                tui::run_tui_with_commands(launcher.as_ref(), store, extra).await
            })
            .await
        }
        Some(Command::Login { provider }) => login(provider).await,
        Some(Command::Config { action: None }) => login(None).await,
        Some(Command::Config {
            action: Some(ConfigCmd::Show),
        }) => {
            let store = secrets::default_store();
            match config::config_path() {
                Some(p) => cmds::config_show(
                    &p,
                    &|k| std::env::var(k).ok(),
                    store.as_ref(),
                    &mut std::io::stdout(),
                ),
                None => no_config_dir(),
            }
        }
        Some(Command::Config {
            action: Some(ConfigCmd::Export),
        }) => {
            let store = secrets::default_store();
            let cfg = match load_config_from(config::config_path().as_deref()) {
                Ok(c) => c,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_FAILED;
                }
            };
            match pipishrimp_cli::onboarding::resolve::resolve(
                &Overrides::default(),
                cfg.as_ref(),
                &|k| std::env::var(k).ok(),
                store.as_ref(),
            ) {
                Ok(r) => {
                    println!("{}", pipishrimp_cli::cmds::provider_export_json(&r));
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("{e}");
                    EXIT_FAILED
                }
            }
        }
        Some(Command::Config {
            action: Some(ConfigCmd::Set { field }),
        }) => {
            let Some(p) = config::config_path() else {
                return no_config_dir();
            };
            let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
            match field {
                SetCmd::Orchestrator { state } => {
                    let store = secrets::default_store();
                    let on = matches!(state, OnOff::On);
                    cmds::config_set_orchestrator(
                        &p,
                        &|k| std::env::var(k).ok(),
                        store.as_ref(),
                        on,
                        &mut out,
                        &mut err,
                    )
                    .await
                }
                SetCmd::WorkerModel { role, model } => {
                    cmds::config_set_worker_model(&p, &role, &model, &mut out, &mut err)
                }
                SetCmd::Provider { id } => cmds::config_set_provider(&p, &id, &mut out, &mut err),
                SetCmd::Model { id } => {
                    let store = secrets::default_store();
                    cmds::config_set_model(
                        &p,
                        &|k| std::env::var(k).ok(),
                        store.as_ref(),
                        &id,
                        &mut out,
                        &mut err,
                    )
                    .await
                }
            }
        }
        Some(Command::Models { provider }) => {
            let store = secrets::default_store();
            let Some(p) = config::config_path() else {
                return no_config_dir();
            };
            cmds::models(
                &p,
                &|k| std::env::var(k).ok(),
                store.as_ref(),
                provider.as_deref(),
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            )
            .await
        }
        Some(Command::Logout { provider, yes }) => {
            let store = secrets::default_store();
            match config::config_path() {
                Some(p) => cmds::logout(
                    store.as_ref(),
                    &p,
                    provider.as_deref(),
                    yes,
                    &mut std::io::stdin().lock(),
                    &mut std::io::stdout(),
                ),
                None => no_config_dir(),
            }
        }
        Some(Command::Pricing { action }) => match action {
            PricingCmd::Status => cmds::pricing_status(
                &mut std::io::stdout(),
                &pipishrimp_engine::pricing::pricing_file_path(),
            ),
            PricingCmd::Update => {
                cmds::pricing_update(&mut std::io::stdout(), &mut std::io::stderr()).await
            }
            PricingCmd::Export => {
                match serde_json::to_string(&pipishrimp_engine::pricing::load_pricing_table()) {
                    Ok(json) => {
                        use std::io::Write;
                        let _ = writeln!(std::io::stdout(), "{json}");
                        0
                    }
                    Err(e) => {
                        eprintln!("could not encode the price table: {e}");
                        1
                    }
                }
            }
        },
        Some(Command::Relay {
            prompt,
            resume,
            chain,
            accept,
            accept_host,
            accept_timeout,
            stage_timeout,
            repair,
            idle_timeout,
            link,
            wait_for_limit,
            review,
            review_rounds,
            detach,
            foreground,
            detached_child,
        }) => {
            use pipishrimp_cli::{relay, relay_defaults, relay_detach};
            use std::io::IsTerminal;
            let cwd = std::env::current_dir().unwrap_or_default();
            let is_bare = resume.is_none() && (chain.is_none() || accept.is_none());
            let is_followup = resume.is_some() && prompt.is_some();
            let use_start_guard = is_bare || is_followup;
            if is_bare && relay_defaults::in_relay() {
                eprintln!("relay: {}", relay_defaults::NESTED_MSG);
                std::process::exit(EXIT_USAGE);
            }
            if resume.is_none()
                && review_rounds.is_some()
                && review.as_deref().is_none_or(|r| r == "none")
            {
                eprintln!("relay: --review-rounds needs --review");
                std::process::exit(EXIT_USAGE);
            }
            if resume.is_none() && accept.is_none() {
                if review.as_deref().is_some_and(|r| r != "none") {
                    eprintln!(
                        "relay: --review needs --accept '<command>' (a review follows a passed check)"
                    );
                    std::process::exit(EXIT_USAGE);
                }
                if accept_host.is_some() {
                    eprintln!(
                        "relay: --accept-host needs --accept '<command>' (the command to run on that host)"
                    );
                    std::process::exit(EXIT_USAGE);
                }
            }
            // Read `-` (or piped input with no task arg) from stdin before setting up the stop
            // flag and signal handler so Ctrl-C still ends a relay waiting on stdin.
            let mut from_stdin = false;
            let task = if resume.is_none() || prompt.is_some() {
                match prompt {
                    Some(p) if p == "-" => {
                        from_stdin = true;
                        let mut text = String::new();
                        if let Err(e) =
                            std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                        {
                            eprintln!("relay: could not read the task from stdin: {e}");
                            std::process::exit(EXIT_USAGE);
                        }
                        if is_followup && text.trim().is_empty() {
                            eprintln!(
                                "relay: the task is empty (give a prompt, or `-` with the task on stdin)"
                            );
                            std::process::exit(EXIT_USAGE);
                        }
                        text
                    }
                    Some(p) => {
                        if is_followup {
                            if p.trim().is_empty() {
                                eprintln!(
                                    "relay: the task is empty (give a prompt, or `-` with the task on stdin)"
                                );
                                std::process::exit(EXIT_USAGE);
                            }
                            if let Err(e) = relay_defaults::check_followup_task(&p, &cwd) {
                                eprintln!("relay: {e}");
                                std::process::exit(EXIT_USAGE);
                            }
                        } else if is_bare {
                            if let Err(e) = relay_defaults::check_bare_task(&p, &cwd) {
                                eprintln!("relay: {e}");
                                std::process::exit(EXIT_USAGE);
                            }
                        }
                        p
                    }
                    None if std::io::stdin().is_terminal() => {
                        eprintln!("relay: {}", relay_defaults::NO_TASK_MSG);
                        std::process::exit(EXIT_USAGE);
                    }
                    None => match relay_defaults::read_stdin_with_timeout(
                        std::time::Duration::from_secs(5),
                    ) {
                        Ok(Some(text)) => {
                            from_stdin = true;
                            text
                        }
                        Ok(None) => {
                            eprintln!("relay: {}", relay_defaults::NO_TASK_MSG);
                            std::process::exit(EXIT_USAGE);
                        }
                        Err(e) => {
                            eprintln!("relay: could not read the task from stdin: {e}");
                            std::process::exit(EXIT_USAGE);
                        }
                    },
                }
            } else {
                String::new()
            };
            let path = std::env::var_os("PATH").unwrap_or_default();
            let log_root = pipishrimp_cli::relay_log::default_root();
            if !detached_child {
                let can_detach = cfg!(unix) && log_root.is_some();
                let (mode, warn_fg) = relay_detach::decide_mode(
                    foreground,
                    detach,
                    resume.is_some() && !is_followup,
                    chain.is_some() && !is_followup,
                    accept.is_some() && !is_followup,
                    can_detach,
                );
                if mode == relay_detach::RunMode::Detached {
                    let Some(root) = log_root else {
                        unreachable!("can_detach requires log_root");
                    };
                    let exe = match std::env::current_exe() {
                        Ok(p) => p,
                        Err(e) => {
                            eprintln!("relay: could not find current executable: {e}");
                            std::process::exit(EXIT_USAGE);
                        }
                    };
                    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                    let child_args = relay_detach::build_child_args(&raw_args);
                    let stop = std::sync::Arc::new(relay::StopFlag::new());
                    spawn_stop_flag_handler(stop.clone());
                    let need_chain_check = resume.is_none() && chain.is_none();
                    let code = tokio::task::spawn_blocking(move || {
                        let start_lock = if use_start_guard {
                            let guard_task = match resume.as_deref() {
                                Some(run_ref) => {
                                    relay::followup_guard_task(&root, &cwd, run_ref, &task)
                                        .unwrap_or_else(|| task.clone())
                                }
                                None => task.clone(),
                            };
                            let lock =
                                match relay_detach::lock_start(&root, &cwd, &guard_task, &stop) {
                                    Ok(lock) => lock,
                                    Err(sig_code) => return sig_code,
                                };
                            if let Some(id) =
                                relay_detach::same_task_running(&root, &cwd, &guard_task)
                            {
                                eprintln!("relay: {}", relay_detach::format_already_running(&id));
                                return EXIT_USAGE;
                            }
                            lock
                        } else {
                            None
                        };
                        if need_chain_check {
                            let now_secs = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_secs() as i64);
                            if let Err(e) =
                                relay_defaults::ensure_any_agent(&path, Some(&root), &cwd, now_secs)
                            {
                                eprintln!("relay: {e}");
                                return EXIT_USAGE;
                            }
                        }
                        relay_detach::spawn_and_wait(
                            &mut std::io::stdout(),
                            &exe,
                            &child_args,
                            &root,
                            from_stdin.then_some(task.as_str()),
                            &stop,
                            start_lock,
                        )
                    })
                    .await
                    .unwrap_or(2);
                    std::process::exit(code);
                }
                if use_start_guard {
                    if let Some(root) = log_root.as_deref() {
                        let guard_task = match resume.as_deref() {
                            Some(run_ref) => relay::followup_guard_task(root, &cwd, run_ref, &task)
                                .unwrap_or_else(|| task.clone()),
                            None => task.clone(),
                        };
                        if let Some(id) = relay_detach::same_task_running(root, &cwd, &guard_task) {
                            eprintln!("relay: {}", relay_detach::format_already_running(&id));
                            std::process::exit(EXIT_USAGE);
                        }
                    }
                }
                if warn_fg {
                    println!("{}", relay_detach::FOREGROUND_NOTE);
                }
            }
            let (picked_chain, chain_from, picked_note, codex_note, agy_note) =
                if resume.is_none() && chain.is_none() {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    match relay_defaults::pick_chain_with_note(
                        &path,
                        log_root.as_deref(),
                        &cwd,
                        now_secs,
                    ) {
                        Ok(picked) => {
                            let specs = picked.agents.iter().map(|p| p.spec.clone()).collect();
                            let note = relay_defaults::format_picked(&picked.agents);
                            let codex_note = picked.codex_note().map(str::to_string);
                            let agy_note = picked.agy_note().map(str::to_string);
                            (
                                Some(specs),
                                Some("picked".to_string()),
                                Some(note),
                                codex_note,
                                agy_note,
                            )
                        }
                        Err(e) => {
                            eprintln!("relay: {e}");
                            std::process::exit(EXIT_USAGE);
                        }
                    }
                } else {
                    (chain.clone(), Some("typed".to_string()), None, None, None)
                };
            let stop = std::sync::Arc::new(relay::StopFlag::new());
            spawn_relay_signal_handler(stop.clone());
            let code = if let Some(run_ref) = resume {
                let req = relay::ResumeOptions {
                    run: run_ref,
                    cwd,
                    log_root,
                    followup: is_followup.then_some(task),
                    chain,
                    accept,
                    accept_host,
                    accept_timeout: accept_timeout.map(std::time::Duration::from_secs),
                    stage_timeout: stage_timeout.map(std::time::Duration::from_secs),
                    repair: repair.map(usize::from),
                    idle_timeout: idle_timeout
                        .map(|s| (s != 0).then_some(std::time::Duration::from_secs(s))),
                    link,
                    wait_for_limit,
                    review,
                    review_rounds: review_rounds.map(usize::from),
                    detached: detached_child,
                };
                tokio::task::spawn_blocking(move || {
                    relay::run_resume_with_stop(&mut std::io::stdout(), &path, &req, &stop)
                })
                .await
                .unwrap_or(2)
            } else {
                let idle_secs = idle_timeout.unwrap_or(relay::DEFAULT_IDLE_TIMEOUT_SECS);
                let unchecked = accept.is_none();
                let default_repair = if chain_from.as_deref() == Some("picked") && !unchecked {
                    relay::PICKED_REPAIR_ROUNDS
                } else {
                    relay::DEFAULT_REPAIR_ROUNDS
                };
                let opts = relay::RelayOptions {
                    task,
                    chain: picked_chain.unwrap_or_default(),
                    accept: accept.unwrap_or_default(),
                    unchecked,
                    chain_from,
                    picked_note,
                    codex_note,
                    agy_note,
                    accept_host,
                    accept_timeout: std::time::Duration::from_secs(
                        accept_timeout.unwrap_or(relay::DEFAULT_ACCEPT_TIMEOUT_SECS),
                    ),
                    stage_timeout: std::time::Duration::from_secs(
                        stage_timeout.unwrap_or(relay::DEFAULT_STAGE_TIMEOUT_SECS),
                    ),
                    repair: usize::from(repair.unwrap_or(default_repair as u8)),
                    idle_timeout: (idle_secs != 0)
                        .then_some(std::time::Duration::from_secs(idle_secs)),
                    result_grace: relay::RESULT_GRACE,
                    repo: cwd,
                    log_root,
                    link: link.unwrap_or_default(),
                    wait_for_limit,
                    review: review.filter(|r| r != "none"),
                    review_rounds: review_rounds.map_or(relay::DEFAULT_REVIEW_ROUNDS, usize::from),
                    detached: detached_child,
                };
                if let Some(note) = pipishrimp_cli::skill_cmd::default_home()
                    .as_deref()
                    .and_then(pipishrimp_cli::skill_cmd::outdated_note)
                {
                    println!("{note}");
                    let _ = std::io::stdout().flush();
                }
                tokio::task::spawn_blocking(move || {
                    relay::run_with_stop(&mut std::io::stdout(), &path, &opts, &stop)
                })
                .await
                .unwrap_or(2)
            };
            std::process::exit(code);
        }
        Some(Command::RelayWait { run, max }) => {
            let Some(root) = pipishrimp_cli::relay_log::default_root() else {
                eprintln!("relay-wait: no data directory available (set PIPI_SHRIMP_DATA_DIR)");
                std::process::exit(EXIT_USAGE);
            };
            let cwd = std::env::current_dir().unwrap_or_default();
            let stop = std::sync::Arc::new(pipishrimp_cli::relay::StopFlag::new());
            spawn_stop_flag_handler(stop.clone());
            let code = tokio::task::spawn_blocking(move || {
                pipishrimp_cli::relay_wait::wait_run(
                    &mut std::io::stdout(),
                    &root,
                    &cwd,
                    run.as_deref(),
                    max,
                    &stop,
                )
            })
            .await
            .unwrap_or(2);
            std::process::exit(code);
        }
        Some(Command::RelayStop { run }) => {
            let Some(root) = pipishrimp_cli::relay_log::default_root() else {
                eprintln!("relay-stop: no data directory available (set PIPI_SHRIMP_DATA_DIR)");
                std::process::exit(EXIT_USAGE);
            };
            let cwd = std::env::current_dir().unwrap_or_default();
            let code = tokio::task::spawn_blocking(move || {
                pipishrimp_cli::relay_wait::stop_run(
                    &mut std::io::stdout(),
                    &root,
                    &cwd,
                    run.as_deref(),
                )
            })
            .await
            .unwrap_or(2);
            std::process::exit(code);
        }
        Some(Command::RelayClean { run, days, yes }) => {
            let Some(root) = pipishrimp_cli::relay_log::default_root() else {
                eprintln!("relay-clean: no data directory available (set PIPI_SHRIMP_DATA_DIR)");
                std::process::exit(2);
            };
            let out = &mut std::io::stdout();
            std::process::exit(match run {
                Some(run) => pipishrimp_cli::relay_clean::run_one(out, &root, &run, yes),
                None => pipishrimp_cli::relay_clean::run(out, &root, days, yes),
            });
        }
        Some(Command::Skill { action }) => match action {
            SkillAction::Install { dir, force } => {
                let bases = match dir {
                    Some(d) => vec![d],
                    None => match pipishrimp_cli::skill_cmd::default_home() {
                        Some(h) => pipishrimp_cli::skill_cmd::default_bases(&h),
                        None => {
                            eprintln!("skill install: HOME is not set, pass --dir");
                            std::process::exit(2);
                        }
                    },
                };
                std::process::exit(pipishrimp_cli::skill_cmd::install_many(
                    &mut std::io::stdout(),
                    &bases,
                    force,
                ));
            }
            SkillAction::Show => {
                std::process::exit(pipishrimp_cli::skill_cmd::show(&mut std::io::stdout()));
            }
        },
        Some(Command::RelayLog { id, json, here }) => {
            let Some(root) = pipishrimp_cli::relay_log::default_root() else {
                eprintln!("relay-log: no data directory available (set PIPI_SHRIMP_DATA_DIR)");
                std::process::exit(2);
            };
            std::process::exit(pipishrimp_cli::relay_log::show(
                &mut std::io::stdout(),
                &root,
                &std::env::current_dir().unwrap_or_default(),
                id.as_deref(),
                here,
                json,
            ));
        }
        Some(Command::RelayStatus { id, json, here }) => {
            let Some(root) = pipishrimp_cli::relay_log::default_root() else {
                eprintln!("relay-status: no data directory available (set PIPI_SHRIMP_DATA_DIR)");
                std::process::exit(2);
            };
            std::process::exit(pipishrimp_cli::relay_status::show(
                &mut std::io::stdout(),
                &root,
                &std::env::current_dir().unwrap_or_default(),
                id.as_deref(),
                here,
                json,
            ));
        }
        Some(Command::Agents { probe, json }) => {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::process::exit(pipishrimp_cli::agents::run(
                &mut std::io::stdout(),
                &path,
                probe,
                json,
            ));
        }
        Some(Command::Doctor) => {
            let store = secrets::default_store();
            let Some(p) = config::config_path() else {
                return no_config_dir();
            };
            let data = pipishrimp_engine::database::get_data_directory();
            cmds::doctor(
                &p,
                &|k| std::env::var(k).ok(),
                store.as_ref(),
                &data,
                &mut std::io::stdout(),
            )
            .await
        }
        Some(Command::Context { prompt }) => cmds::context(
            &pipishrimp_cli::session::ContextLoader::from_process(),
            prompt,
            &mut std::io::stdout(),
        ),
        Some(Command::Plugin { action }) => plugin(action).await,
        Some(Command::Research { action }) => research(action).await,
        Some(Command::Mcp {
            action:
                McpCmd::Add {
                    name,
                    env,
                    pass_env,
                    timeout,
                    command,
                },
        }) => pipishrimp_cli::mcp_add::add(
            &pipishrimp_cli::mcp_add::McpAdd {
                name,
                command,
                env,
                pass_env,
                timeout_secs: timeout,
            },
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        ),
        Some(Command::Man) => {
            use clap::CommandFactory;
            let mut buf = Vec::new();
            match clap_mangen::Man::new(Cli::command()).render(&mut buf) {
                Ok(()) => {
                    let _ = std::io::stdout().write_all(&buf);
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    EXIT_FAILED
                }
            }
        }
        Some(Command::Completions { shell }) => {
            use clap::CommandFactory;
            let mut cmd = Cli::command();
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut cmd, "pipishrimp", &mut buf);
            // `| head` closing the pipe early is not an error worth a panic.
            let _ = std::io::stdout().write_all(&buf);
            EXIT_OK
        }
        Some(Command::Serve) => {
            #[cfg(unix)]
            exit_serve_on_signal();
            // stdout carries the protocol; diagnostics go to stderr.
            let code = report(async {
                // The desktop's Agents panel settings live in config.toml, shared with the CLI.
                let config =
                    std::sync::Arc::new(pipishrimp_cli::serve_config::SavedConfigStore::load());
                pipishrimp_runtime::serve_engine_with_config(
                    tokio::io::stdin(),
                    tokio::io::stdout(),
                    Some(config),
                )
                .await
                .map_err(Into::into)
            })
            .await;
            // Cancelled turns may not have dropped their commands yet.
            #[cfg(unix)]
            kill_all_children();
            code
        }
        Some(Command::DemoOrchestrator) => report(pipishrimp_cli::demo::run_demo()).await,
        Some(Command::Run {
            prompt,
            json,
            continue_session,
            session,
            cd,
            images,
            append_system_prompt,
            no_stdin,
            accept,
            accept_timeout,
            permission_mode,
            provider,
            model,
            effort,
            base_url,
            quiet,
            verbose,
            orchestrate,
            worker_model,
            max_rounds,
            goal,
        }) => {
            // Usage errors: scripts reading --json still get their result record.
            let usage_error = |msg: String| -> i32 {
                eprintln!("error: {msg}");
                if json {
                    pipishrimp_cli::headless::write_failure_record(
                        &mut std::io::stdout(),
                        EXIT_USAGE,
                        &msg,
                    );
                }
                EXIT_USAGE
            };
            if let Some(dir) = &cd {
                if let Err(e) = std::env::set_current_dir(dir) {
                    return usage_error(format!("cannot work in {}: {e}", dir.display()));
                }
                CD_USED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let prompt = if prompt == "-" {
                let mut text = String::new();
                match std::io::Read::read_to_string(&mut std::io::stdin(), &mut text) {
                    Ok(_) => text,
                    Err(e) => {
                        return usage_error(format!("could not read the prompt from stdin: {e}"));
                    }
                }
            } else if !no_stdin
                && std::env::var("PIPISHRIMP_NO_STDIN").map_or(true, |v| v != "1")
                && pipishrimp_cli::stdin_ctx::stdin_is_piped()
            {
                // `cat log | pipishrimp run "explain this"`: the input is context for the task.
                use pipishrimp_cli::stdin_ctx as sc;
                match sc::read_piped(std::io::stdin(), sc::first_data_timeout(), sc::CAP_BYTES) {
                    sc::Piped::Data(input, cut) => {
                        if cut {
                            eprintln!(
                                "note: piped input is longer than {} KB; only the start is used",
                                sc::CAP_BYTES / 1024
                            );
                        }
                        sc::with_context(&prompt, &input, cut)
                    }
                    sc::Piped::Nothing => prompt,
                    sc::Piped::Silent => {
                        eprintln!("note: no piped input arrived in time; continuing without it (PIPISHRIMP_STDIN_WAIT=<seconds> waits longer for a slow command; --no-stdin or `< /dev/null` skips the wait)");
                        prompt
                    }
                }
            } else {
                prompt
            };
            if prompt.trim().is_empty() {
                usage_error("prompt must not be empty".into())
            } else {
                run(
                    prompt,
                    json,
                    accept,
                    permission_mode.into(),
                    Overrides {
                        provider,
                        model,
                        base_url,
                    },
                    (quiet, verbose),
                    (orchestrate, worker_model),
                    (
                        max_rounds,
                        goal.filter(|g| !g.trim().is_empty()),
                        accept_timeout,
                    ),
                    effort,
                    append_system_prompt.filter(|t| !t.trim().is_empty()),
                    {
                        let mut loaded = Vec::new();
                        for p in &images {
                            match pipishrimp_cli::tui::mentions::load_image(p) {
                                Ok(i) => loaded.push(i),
                                Err(e) => return usage_error(format!("--image {e}")),
                            }
                        }
                        loaded
                    },
                    match (continue_session, session) {
                        (_, Some(id)) => pipishrimp_cli::session::SessionPick::Id(id),
                        (true, None) => pipishrimp_cli::session::SessionPick::Latest,
                        _ => pipishrimp_cli::session::SessionPick::New,
                    },
                )
                .await
            }
        }
    }
}

async fn plugin(action: PluginCmd) -> i32 {
    use pipishrimp_cli::plugin_cmds as pc;
    use pipishrimp_cli::plugin_net as pn;
    use std::io::IsTerminal;
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let paths = match pc::paths_or_err(&mut err) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let tty = std::io::stdin().is_terminal();
    match action {
        PluginCmd::Install {
            source,
            link,
            yes,
            force,
        } => {
            // An existing directory is a local install (phase 1); a bare name is the registry.
            let path = std::path::Path::new(&source);
            if path.is_dir() {
                if pn::is_registry_spec(&source) && !source.contains('/') {
                    let _ = writeln!(
                        err,
                        "note: ./{source} is a directory, installing it (not the registry plugin of the same name)"
                    );
                }
                pc::install_cmd(
                    &paths,
                    path,
                    (link, force, yes),
                    tty,
                    &mut std::io::stdin().lock(),
                    &mut out,
                    &mut err,
                )
            } else if pn::is_registry_spec(&source) {
                if link {
                    let _ = writeln!(err, "error: --link needs a local directory");
                    return 2;
                }
                pn::install_registry_cmd(
                    &paths,
                    &source,
                    (force, yes),
                    tty,
                    &mut std::io::stdin().lock(),
                    &mut out,
                    &mut err,
                )
                .await
            } else {
                let _ = writeln!(
                    err,
                    "error: '{source}' is not a directory and not a registry plugin name (use a name like `docs-skills[@version]` or a directory with plugin.toml)"
                );
                2
            }
        }
        PluginCmd::List => pc::list_cmd(&paths, &mut out, &mut err),
        PluginCmd::Commands => cmds::plugin_commands(
            &pipishrimp_cli::session::ContextLoader::from_process(),
            &mut out,
        ),
        PluginCmd::Expand { input } => cmds::plugin_expand(
            &pipishrimp_cli::session::ContextLoader::from_process(),
            &input,
            &mut out,
        ),
        PluginCmd::Info { name } => {
            // Installed plugins are described from disk; the registry is consulted only for
            // plugins that came from it (or are not installed at all).
            let installed = pipishrimp_plugins::inspect_all(&paths, pc::CLI_VERSION)
                .unwrap_or_default()
                .into_iter()
                .find(|s| s.name == name);
            match installed {
                Some(s) => {
                    let code = pc::info_cmd(&paths, &name, &mut out, &mut err);
                    if s.source.starts_with("registry:") {
                        pn::info_registry_cmd(&paths, &name, true, &mut out, &mut err).await;
                    }
                    code
                }
                None => pn::info_registry_cmd(&paths, &name, false, &mut out, &mut err).await,
            }
        }
        PluginCmd::Enable { name } => pc::enable_cmd(&paths, &name, true, &mut out, &mut err),
        PluginCmd::Disable { name } => pc::enable_cmd(&paths, &name, false, &mut out, &mut err),
        PluginCmd::Env {
            name,
            settings,
            unset,
        } => pc::env_cmd(&paths, &name, &settings, &unset, &mut out, &mut err),
        PluginCmd::Remove { name } => pc::remove_cmd(&paths, &name, &mut out, &mut err),
        PluginCmd::Search { term } => {
            pn::search_cmd(&paths, term.as_deref(), &mut out, &mut err).await
        }
        PluginCmd::Update { name, check, yes } => {
            pn::update_cmd(
                &paths,
                name.as_deref(),
                (check, yes),
                tty,
                &mut std::io::stdin().lock(),
                &mut out,
                &mut err,
            )
            .await
        }
        PluginCmd::Refresh => pn::refresh_cmd(&paths, &mut out, &mut err).await,
        PluginCmd::Pack {
            dir,
            out: out_dir,
            base_url,
            index,
            signature,
        } => pn::pack_cmd(
            &dir,
            out_dir.as_deref().unwrap_or(std::path::Path::new(".")),
            base_url.as_deref(),
            index.as_deref(),
            signature.as_deref(),
            &mut out,
            &mut err,
        ),
        PluginCmd::Trust { action } => {
            use pipishrimp_cli::plugin_trust as pt;
            let Some(cfg_path) = config::config_path() else {
                return no_config_dir();
            };
            match action {
                TrustCmd::Add { id, key, comment } => {
                    pt::trust_add(&cfg_path, &id, &key, comment.as_deref(), &mut out, &mut err)
                }
                TrustCmd::List => pt::trust_list(&cfg_path, &mut out, &mut err),
                TrustCmd::Remove { id } => pt::trust_remove(&cfg_path, &id, &mut out, &mut err),
            }
        }
    }
}

fn no_config_dir() -> i32 {
    eprintln!("error: no config directory available (set PIPISHRIMP_CONFIG_DIR)");
    EXIT_FAILED
}

async fn login(provider: Option<String>) -> i32 {
    if let Some(id) = provider {
        if providers::find(&id).is_none() {
            let ids: Vec<&str> = providers::PROVIDERS.iter().map(|p| p.id).collect();
            eprintln!(
                "error: unknown provider '{id}'; choose one of: {}",
                ids.join(", ")
            );
            return EXIT_USAGE;
        }
        state::set_start_provider(&id);
    }
    {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            eprintln!("login needs a terminal; for scripts, export the provider's API key (for example ANTHROPIC_API_KEY) and run `pipishrimp config set provider <id>`");
            return EXIT_USAGE;
        }
    }
    let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
    report(tui::run_login(store)).await
}

async fn research(action: ResearchCmd) -> i32 {
    use pipishrimp_cli::research as r;
    let dir_of = |d: Option<std::path::PathBuf>| d.unwrap_or_else(|| std::path::PathBuf::from("."));
    report(async move {
        match action {
            ResearchCmd::Init { dir } => {
                let repo = r::git::toplevel(&dir_of(dir))?;
                r::git::exclude_state_dir(&repo)?;
                std::fs::create_dir_all(r::state_dir(&repo))?;
                let p = r::brief_path(&repo);
                if p.exists() {
                    println!("{} already exists", p.display());
                } else {
                    std::fs::write(&p, serde_json::to_string_pretty(&r::Brief::template())?)?;
                    println!("wrote {}", p.display());
                }
                println!("Fill it in, or run `pipishrimp` here and use /research to plan it with the agent.\nThen: pipishrimp research run");
                Ok(())
            }
            ResearchCmd::Status { dir } => {
                let repo = r::git::toplevel(&dir_of(dir))?;
                println!("{}", r::status_text(&repo).trim_end());
                Ok(())
            }
            ResearchCmd::Run { dir, patience, max_experiments, model } => {
                let repo = r::git::toplevel(&dir_of(dir))?;
                let mut brief = r::load_brief(&repo)?;
                if let Some(p) = patience {
                    brief.patience = p;
                }
                if let Some(m) = max_experiments {
                    brief.max_experiments = m;
                }
                if model.is_some() {
                    brief.model = model;
                }
                brief.validate()?;
                let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let flag = cancel.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    eprintln!("\nstopping: the experiment in progress is discarded (Ctrl-C again to quit now)...");
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = tokio::signal::ctrl_c().await;
                    r::kill_live_agents();
                    std::process::exit(130);
                });
                // `kill` / a CI timeout: the agent runs in its own process group and would
                // otherwise keep editing (and spending tokens) after this process is gone.
                #[cfg(unix)]
                tokio::spawn(async {
                    use tokio::signal::unix::{signal, SignalKind};
                    let (Ok(mut term), Ok(mut hup)) =
                        (signal(SignalKind::terminate()), signal(SignalKind::hangup()))
                    else {
                        return;
                    };
                    let code = tokio::select! { _ = term.recv() => 143, _ = hup.recv() => 129 };
                    r::kill_live_agents();
                    std::process::exit(code);
                });
                let agent = r::ExeAgent {
                    model: brief.model.clone(),
                    timeout_secs: brief.agent_timeout_secs,
                    cancel: cancel.clone(),
                    exe: None,
                };
                let repo2 = repo.clone();
                let summary = tokio::task::spawn_blocking(move || {
                    r::run_loop(&repo2, &brief, &agent, &mut std::io::stdout(), &cancel)
                })
                .await??;
                println!(
                    "\nstopped: {}\nbaseline {} -> best {} after {} experiments",
                    summary.stop, summary.baseline, summary.best, summary.experiments
                );
                match summary.best_branch {
                    Some(b) => println!(
                        "best version is on branch {b}; review it and `git merge --no-edit {b}` when happy"
                    ),
                    None => println!("no experiment beat the baseline"),
                }
                Ok(())
            }
        }
    })
    .await
}

fn spawn_stop_flag_handler(stop: Arc<pipishrimp_cli::relay::StopFlag>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut int), Ok(mut term)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return;
        };
        let mut hup = (!hangup_is_ignored())
            .then(|| signal(SignalKind::hangup()).ok())
            .flatten();
        tokio::spawn(async move {
            let hung_up = async {
                match hup.as_mut() {
                    Some(hup) => hup.recv().await,
                    None => std::future::pending().await,
                }
            };
            let code = tokio::select! {
                _ = int.recv() => 130,
                _ = term.recv() => 143,
                _ = hung_up => 129,
            };
            stop.request(code);
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.request(130);
    });
}

fn spawn_relay_signal_handler(stop: Arc<pipishrimp_cli::relay::StopFlag>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        // Register before relay spawns any child so an early signal is not missed.
        let (Ok(mut int), Ok(mut term)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return;
        };
        // A closed terminal or lost ssh session does not reach the agent's process group. Under
        // `nohup` the hangup is ignored, and a handler here would undo that.
        let mut hup = (!hangup_is_ignored())
            .then(|| signal(SignalKind::hangup()).ok())
            .flatten();
        tokio::spawn(async move {
            let hung_up = async {
                match hup.as_mut() {
                    Some(hup) => hup.recv().await,
                    None => std::future::pending().await,
                }
            };
            let first = tokio::select! {
                _ = int.recv() => 130,
                _ = term.recv() => 143,
                _ = hung_up => 129,
            };
            stop.request(first);
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"\nstopping: terminating the running command (send SIGINT/SIGTERM again to quit now)...\n",
            );
            let second = tokio::select! {
                _ = int.recv() => 130,
                _ = term.recv() => 143,
            };
            pipishrimp_core::external::kill_live_groups();
            std::process::exit(second);
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.request(130);
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"\nstopping: terminating the running command (Ctrl-C again to quit now)...\n",
        );
        let _ = tokio::signal::ctrl_c().await;
        pipishrimp_core::external::kill_live_groups();
        std::process::exit(130);
    });
}

#[cfg(unix)]
fn hangup_is_ignored() -> bool {
    // SAFETY: a null new action only reads the current one into a zeroed struct.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0
            && old.sa_sigaction == libc::SIG_IGN
    }
}

/// SIGINT/SIGTERM/SIGHUP end a headless run cleanly: tool processes live in their own process
/// groups (so a timeout can kill them whole), which means neither Ctrl-C in a terminal nor a
/// `kill` reaches them. Without this they outlive the CLI.
/// Set when `run --cd` moved the process: the printed resume command must move there too.
static CD_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The command that resumes this run from the shell it was started in.
fn resume_command(session: Option<&str>, cd: Option<&std::path::Path>) -> String {
    let mut cmd = String::from("pipishrimp run");
    if let Some(dir) = cd {
        let d = dir.display().to_string();
        if d.chars()
            .all(|c| c.is_alphanumeric() || "/._-+".contains(c))
        {
            cmd.push_str(&format!(" --cd {d}"));
        } else {
            cmd.push_str(&format!(" --cd '{}'", d.replace('\'', r"'\''")));
        }
    }
    match session {
        Some(id) => cmd.push_str(&format!(" --session {id}")),
        None => cmd.push_str(" -c"),
    }
    cmd + " \"continue\""
}

/// Kill external agent, tool, acceptance and plugin children so none outlive the CLI.
#[cfg(unix)]
fn kill_all_children() {
    // First: the tool kill below can block, and the bounded variant then gives up.
    pipishrimp_core::external::kill_live_groups();
    pipishrimp_engine::tools::process_manager::kill_all();
    pipishrimp_core::completion::acceptance::kill_running();
    pipishrimp_plugins::supervisor::shutdown_all();
}

/// [`kill_all_children`] for the signal watchdog: the tool kill waits for a per-process lock and
/// 100 ms between SIGTERM and SIGKILL, and the exit must come even when that hangs.
#[cfg(unix)]
fn kill_all_children_within(limit: std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        kill_all_children();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(limit);
}

/// `serve` ended by a signal: take the running commands (in their own process groups) along.
#[cfg(unix)]
fn exit_serve_on_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    tokio::spawn(async move {
        let code = tokio::select! {
            _ = int.recv() => 130,
            _ = term.recv() => 143,
            _ = hup.recv() => 129,
        };
        kill_all_children_within(std::time::Duration::from_millis(500));
        exit_now(code);
    });
}

#[cfg(unix)]
fn exit_now(code: i32) {
    std::process::exit(code);
}

#[cfg(unix)]
async fn run_json_shutdown(
    done_rx: tokio::sync::oneshot::Receiver<()>,
    code: i32,
    watchdog_delay: std::time::Duration,
    kill_all: impl FnOnce(),
    kill_bounded: impl FnOnce() + Send + 'static,
    exit: impl Fn(i32) + Clone + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let watchdog_exit = exit.clone();
    let watchdog = std::thread::spawn(move || {
        if matches!(
            stop_rx.recv_timeout(watchdog_delay),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            kill_bounded();
            watchdog_exit(code);
        }
    });
    let _ = done_rx.await;
    kill_all();
    exit(code);
    let _ = stop_tx.send(());
    watchdog
}

#[cfg(unix)]
fn exit_on_signal(
    interrupt: pipishrimp_cli::headless::Interrupt,
    done_rx: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return;
    };
    tokio::spawn(async move {
        let (code, name) = tokio::select! {
            _ = int.recv() => (130, "SIGINT"),
            _ = term.recv() => (143, "SIGTERM"),
            _ = hup.recv() => (129, "SIGHUP"),
        };
        // Kill tool/acceptance/plugin children first so none outlive the CLI.
        kill_all_children();
        let cd = CD_USED
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| std::env::current_dir().ok())
            .flatten();
        let resume = resume_command(
            pipishrimp_cli::headless::current_session_id().as_deref(),
            cd.as_deref(),
        );
        // Not eprintln!: the terminal may already be gone (SIGHUP).
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("\ninterrupted ({name}); resume with: {resume}\n").as_bytes(),
        );
        interrupt.trigger(code, name);
        // Exit within about a second even if stdout is blocked on a single-core runtime.
        let _ = run_json_shutdown(
            done_rx,
            code,
            std::time::Duration::from_millis(700),
            kill_all_children,
            || kill_all_children_within(std::time::Duration::from_millis(500)),
            exit_now,
        )
        .await;
    });
}

#[cfg(not(unix))]
fn exit_on_signal(
    _interrupt: pipishrimp_cli::headless::Interrupt,
    _done_rx: tokio::sync::oneshot::Receiver<()>,
) {
}

async fn report(f: impl std::future::Future<Output = anyhow::Result<()>>) -> i32 {
    match f.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            EXIT_FAILED
        }
    }
}

fn load_config_from(path: Option<&std::path::Path>) -> Result<Option<config::Config>, String> {
    let Some(p) = path else {
        return Ok(None);
    };
    config::load_from(p).map_err(|e| format!("cannot read {}: {e}", p.display()))
}

#[allow(clippy::too_many_arguments)]
async fn run(
    prompt: String,
    json: bool,
    accept: Vec<String>,
    permission_mode: PermissionMode,
    ov: Overrides,
    (quiet, verbose): (bool, bool),
    (orchestrate, worker_model): (bool, Option<String>),
    (max_rounds, goal, accept_timeout): (Option<u32>, Option<String>, Option<u64>),
    effort: Option<String>,
    append_system_prompt: Option<String>,
    images: Vec<pipishrimp_protocol::ToolImage>,
    session: pipishrimp_cli::session::SessionPick,
) -> i32 {
    let store = secrets::default_store();
    let setup_failed = |code: i32, msg: String| {
        eprintln!("error: {msg}");
        if json {
            pipishrimp_cli::headless::write_failure_record(&mut std::io::stdout(), code, &msg);
        }
        code
    };
    let cfg = match load_config_from(config::config_path().as_deref()) {
        Ok(c) => c,
        Err(msg) => return setup_failed(EXIT_FAILED, msg),
    };
    let resolved = match resolve(
        &ov,
        cfg.as_ref(),
        &|k| std::env::var(k).ok(),
        store.as_ref(),
    ) {
        Ok(r) => r,
        Err(e @ (ResolveError::NotConfigured(_) | ResolveError::Invalid(_))) => {
            return setup_failed(EXIT_USAGE, e.to_string());
        }
    };
    let orchestrator = pipishrimp_cli::orchestrator::run_config_for(
        cfg.as_ref(),
        resolved.provider.id,
        ov.model.is_some(),
        orchestrate,
        worker_model.as_deref(),
    );
    // Without `--json` too: the run has to cancel its turn so the spent usage is stored.
    let interrupt = pipishrimp_cli::headless::Interrupt::new();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    exit_on_signal(interrupt.clone(), done_rx);
    let setup_or_interrupt = |code: i32, msg: String| {
        if let Some(sig) = interrupt.get() {
            if json {
                pipishrimp_cli::headless::write_interrupted_record(&mut std::io::stdout(), sig, 0);
            }
            return sig.code;
        }
        setup_failed(code, msg)
    };
    let launcher = match default_launcher() {
        Ok(l) => l,
        Err(e) => {
            let code = setup_or_interrupt(EXIT_FAILED, e.to_string());
            drop(done_tx);
            return code;
        }
    };
    let transport = match launcher.launch() {
        Ok(t) => t,
        Err(e) => {
            let code = setup_or_interrupt(EXIT_FAILED, format!("could not start core: {e}"));
            drop(done_tx);
            return code;
        }
    };
    if let Some(sig) = interrupt.get() {
        if json {
            pipishrimp_cli::headless::write_interrupted_record(&mut std::io::stdout(), sig, 0);
        }
        drop(done_tx);
        return sig.code;
    }
    let (client, events) = Client::connect(transport);
    let opts = RunOptions {
        json,
        accept,
        accept_timeout,
        resolved: Some(resolved),
        quiet,
        verbose,
        context: pipishrimp_cli::session::ContextLoader::from_process(),
        orchestrator,
        max_tool_rounds: max_rounds,
        goal,
        // `--effort`, else PIPISHRIMP_EFFORT (read by the engine), else the saved `effort`.
        effort: effort.or_else(|| config::saved_effort(cfg.as_ref())),
        session,
        append_system_prompt,
        images,
        interrupt: Some(interrupt.clone()),
        pipe_check: pipishrimp_cli::headless::default_pipe_check(),
        ..RunOptions::new(prompt, permission_mode)
    };
    let code = run_headless(
        client,
        events,
        opts,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await;
    // The turn was not cancelled: it may have started another command since the first kill, and
    // returning from here can end the process before the signal task gets to kill again.
    #[cfg(unix)]
    if interrupt.get().is_some() {
        kill_all_children();
    }
    drop(done_tx);
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// An `agent:<name>` worker runs through `external`, in a process group of its own.
    #[cfg(unix)]
    #[test]
    fn killing_all_children_takes_external_agents_along() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "touch ready; exec sleep 30"])
            .current_dir(dir.path());
        let agent = std::thread::spawn(move || {
            pipishrimp_core::external::run_limited(
                command,
                std::time::Duration::from_secs(60),
                None,
            )
        });
        let started = std::time::Instant::now();
        while !dir.path().join("ready").exists() {
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        kill_all_children();
        let outcome = agent.join().unwrap().unwrap();
        assert_eq!(outcome.exit, None, "the agent was not killed");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn load_config_from_reports_corrupt_toml() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        assert_eq!(load_config_from(None), Ok(None));
        assert_eq!(load_config_from(Some(&p)), Ok(None));
        std::fs::write(&p, "provider = [broken\n").unwrap();
        let err = load_config_from(Some(&p)).unwrap_err();
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn the_resume_command_names_the_session_and_the_cd_folder() {
        use std::path::Path;
        assert_eq!(
            resume_command(Some("s-1"), Some(Path::new("/w/proj"))),
            "pipishrimp run --cd /w/proj --session s-1 \"continue\""
        );
        assert_eq!(
            resume_command(Some("s-1"), None),
            "pipishrimp run --session s-1 \"continue\""
        );
        assert_eq!(
            resume_command(None, Some(Path::new("/w/it's here"))),
            "pipishrimp run --cd '/w/it'\\''s here' -c \"continue\""
        );
    }

    #[test]
    fn man_page_renders_with_the_commands() {
        let mut buf = Vec::new();
        clap_mangen::Man::new(Cli::command())
            .render(&mut buf)
            .unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.starts_with(".ie \\n(.g .ds Aq") || text.contains(".TH pipishrimp"),
            "{}",
            &text[..200]
        );
        assert!(text.contains("completions") && text.contains("doctor"));
    }

    #[test]
    fn long_version_names_the_build() {
        assert!(LONG_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(LONG_VERSION.contains("\ntarget: "));
    }

    #[test]
    fn run_effort_takes_the_five_levels_only() {
        use clap::Parser;
        let effort = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.command) {
            Ok(Some(Command::Run { effort, .. })) => Ok(effort),
            Ok(_) => panic!("not a run"),
            Err(e) => Err(e.kind()),
        };
        assert_eq!(
            effort(&["pipishrimp", "run", "x", "--effort", "medium"]),
            Ok(Some("medium".into()))
        );
        assert_eq!(effort(&["pipishrimp", "run", "x"]), Ok(None));
        assert_eq!(
            effort(&["pipishrimp", "run", "x", "--effort", "turbo"]),
            Err(clap::error::ErrorKind::InvalidValue)
        );
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn completions_cover_every_shell_and_subcommand() {
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
            clap_complete::Shell::Elvish,
            clap_complete::Shell::PowerShell,
        ] {
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "pipishrimp", &mut buf);
            let text = String::from_utf8(buf).unwrap();
            for sub in [
                "run",
                "doctor",
                "plugin",
                "completions",
                "relay-wait",
                "relay-stop",
            ] {
                assert!(text.contains(sub), "{shell}: {sub}");
            }
        }
    }

    #[test]
    fn here_conflicts_with_a_run_id() {
        for cmd in ["relay-status", "relay-log"] {
            assert!(Cli::try_parse_from(["pipishrimp", cmd, "--here"]).is_ok());
            assert!(Cli::try_parse_from(["pipishrimp", cmd, "last", "--here"]).is_err());
        }
    }

    #[test]
    fn relay_wait_for_limit_flag_parses_durations() {
        let base = [
            "pipishrimp",
            "relay",
            "task",
            "--chain",
            "agy",
            "--accept",
            "true",
        ];
        let parsed = Cli::try_parse_from(base).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                wait_for_limit: None,
                ..
            })
        ));
        let mut with_wait = base.to_vec();
        with_wait.extend(["--wait-for-limit", "90m"]);
        let parsed = Cli::try_parse_from(with_wait).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                wait_for_limit: Some(d),
                ..
            }) if d == std::time::Duration::from_secs(90 * 60)
        ));
        let mut bad = base.to_vec();
        bad.extend(["--wait-for-limit", "nonsense"]);
        assert!(Cli::try_parse_from(bad).is_err());
    }

    #[test]
    fn relay_accept_host_and_repair_flags_parse() {
        let base = [
            "pipishrimp",
            "relay",
            "task",
            "--chain",
            "agy",
            "--accept",
            "true",
        ];
        let parsed = Cli::try_parse_from(base).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                accept_host: None,
                repair: None,
                ..
            })
        ));
        let mut with_flags = base.to_vec();
        with_flags.extend(["--accept-host", "build:/srv/repo", "--repair", "5"]);
        let parsed = Cli::try_parse_from(with_flags).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                accept_host: Some(ref h),
                repair: Some(5),
                ..
            }) if h == "build:/srv/repo"
        ));
        let mut too_high = base.to_vec();
        too_high.extend(["--repair", "6"]);
        assert!(Cli::try_parse_from(too_high).is_err());
        let mut negative = base.to_vec();
        negative.extend(["--repair", "-1"]);
        assert!(Cli::try_parse_from(negative).is_err());
    }

    #[test]
    fn relay_resume_flags_parse() {
        let parsed = Cli::try_parse_from(["pipishrimp", "relay", "--resume", "last"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                prompt: None,
                resume: Some(ref r),
                chain: None,
                accept: None,
                accept_host: None,
                accept_timeout: None,
                stage_timeout: None,
                repair: None,
                idle_timeout: None,
                link: None,
                wait_for_limit: None,
                review: None,
                review_rounds: None,
                detach: false,
                foreground: false,
                detached_child: false,
            }) if r == "last"
        ));
        assert!(Cli::try_parse_from([
            "pipishrimp",
            "relay",
            "fix the bug",
            "--detach",
            "--foreground"
        ])
        .is_err());
        let parsed =
            Cli::try_parse_from(["pipishrimp", "relay", "--resume", "abc", "prompt"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                prompt: Some(ref p),
                resume: Some(ref r),
                ..
            }) if r == "abc" && p == "prompt"
        ));
        let parsed = Cli::try_parse_from(["pipishrimp", "relay", "--resume", "abc", "-"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                prompt: Some(ref p),
                resume: Some(ref r),
                ..
            }) if r == "abc" && p == "-"
        ));
        assert!(Cli::try_parse_from([
            "pipishrimp",
            "relay",
            "--resume",
            "abc",
            "--stage-timeout",
            "0"
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["pipishrimp", "relay", "--chain", "agy", "--accept", "true"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["pipishrimp", "relay", "task", "--accept", "true"]).is_ok());
        assert!(Cli::try_parse_from(["pipishrimp", "relay", "task", "--chain", "agy"]).is_ok());
        let parsed = Cli::try_parse_from([
            "pipishrimp",
            "relay",
            "--resume",
            "abc",
            "--chain",
            "agy,claude",
            "--accept",
            "cargo test",
            "--idle-timeout",
            "0",
            "--repair",
            "2",
            "--link",
            "node_modules,.venv",
            "--wait-for-limit",
            "30m",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Relay {
                prompt: None,
                resume: Some(ref r),
                chain: Some(ref c),
                accept: Some(ref a),
                idle_timeout: Some(0),
                repair: Some(2),
                link: Some(ref l),
                wait_for_limit: Some(d),
                ..
            }) if r == "abc"
                && c == &vec!["agy".to_string(), "claude".to_string()]
                && a == "cargo test"
                && l == &vec!["node_modules".to_string(), ".venv".to_string()]
                && d == std::time::Duration::from_secs(30 * 60)
        ));
    }

    /// A bad `run --json` flag combination is exit 2 and still one result record. Plain `run`
    /// and `--help` leave stdout alone.
    #[test]
    fn run_json_usage_errors_print_one_result_record() {
        let parse_out = |args: &[&str]| {
            let err = Cli::try_parse_from(args).err().unwrap();
            let owned: Vec<String> = args.iter().copied().map(str::to_owned).collect();
            let mut buf = Vec::new();
            let code = finish_parse_error_with(&owned, &err, &mut buf);
            (code, String::from_utf8(buf).unwrap(), clap_usage_text(&err))
        };
        let record = |out: &str| -> serde_json::Value {
            assert_eq!(out.trim().lines().count(), 1, "{out}");
            serde_json::from_str(out.trim()).unwrap()
        };
        let (code, out, msg) = parse_out(&[
            "pipishrimp",
            "run",
            "task",
            "--json",
            "--quiet",
            "--verbose",
        ]);
        assert_eq!(code, EXIT_USAGE);
        let v = record(&out);
        assert_eq!(v["type"], "result");
        assert_eq!(v["exitCode"], EXIT_USAGE);
        assert_eq!(v["isError"], true);
        assert_eq!(v["status"], "failed");
        assert_eq!(v["result"], "");
        assert!(v["sessionId"].is_null());
        assert_eq!(v["toolCalls"].as_i64(), Some(0));
        assert_eq!(v["error"], msg.as_str());
        assert!(msg.contains("cannot be used with"), "conflict text: {msg}");

        let (code, out, _) = parse_out(&["pipishrimp", "run", "task", "--quiet", "--verbose"]);
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(out, "");

        let (code, out, _) = parse_out(&[
            "pipishrimp",
            "run",
            "task",
            "--json=false",
            "--quiet",
            "--verbose",
        ]);
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(out, "", "--json=false is not json mode");

        let (code, out, msg) =
            parse_out(&["pipishrimp", "run", "task", "--json", "--worker-model", "x"]);
        assert_eq!(code, EXIT_USAGE);
        let v = record(&out);
        assert_eq!(v["exitCode"], EXIT_USAGE);
        assert!(
            msg.contains("orchestrate") && v["error"] == msg.as_str(),
            "{msg}"
        );

        let (code, out, _) = parse_out(&["pipishrimp", "run", "--json", "--help"]);
        assert_eq!(code, 0);
        assert_eq!(out, "");

        let (code, out, _) = parse_out(&["pipishrimp", "doctor", "--json"]);
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(out, "", "a non-run command writes no result record");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn json_shutdown_kills_children_before_exit() {
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        done_tx.send(()).unwrap();
        let log_all = log.clone();
        let log_bounded = log.clone();
        let log_exit = log.clone();
        let watchdog = run_json_shutdown(
            done_rx,
            130,
            std::time::Duration::from_secs(5),
            move || log_all.lock().unwrap().push("kill_all"),
            move || log_bounded.lock().unwrap().push("kill_bounded"),
            move |_| log_exit.lock().unwrap().push("exit"),
        )
        .await;
        watchdog.join().unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["kill_all", "exit"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn json_shutdown_watchdog_kills_children_before_exit() {
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let (fired_tx, fired_rx) = tokio::sync::oneshot::channel();
        let fired = Arc::new(std::sync::Mutex::new(Some(fired_tx)));
        let log_all = log.clone();
        let log_bounded = log.clone();
        let log_exit = log.clone();
        let task = tokio::spawn(run_json_shutdown(
            done_rx,
            143,
            std::time::Duration::from_millis(20),
            move || log_all.lock().unwrap().push("kill_all"),
            move || log_bounded.lock().unwrap().push("kill_bounded"),
            move |_| {
                log_exit.lock().unwrap().push("exit");
                if let Some(tx) = fired.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), fired_rx)
            .await
            .expect("watchdog should fire")
            .unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["kill_bounded", "exit"]);
        drop(done_tx);
        let watchdog = task.await.unwrap();
        watchdog.join().unwrap();
    }
}
