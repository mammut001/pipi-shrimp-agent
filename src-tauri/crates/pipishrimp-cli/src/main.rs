use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use pipishrimp_cli::client::Client;
use pipishrimp_cli::cmds;
use pipishrimp_cli::headless::{run_headless, RunOptions, EXIT_FAILED, EXIT_USAGE};
use pipishrimp_cli::launcher::default_launcher;
use pipishrimp_cli::onboarding::resolve::{resolve, Overrides, ResolveError};
use pipishrimp_cli::onboarding::{config, providers, secrets, state};
use pipishrimp_cli::tui;
use pipishrimp_protocol::PermissionMode;

const HELP_EXAMPLES: &str = "\
Examples:
  pipishrimp                         open the interactive chat (first run walks you through setup)
  pipishrimp login                   choose a provider and save its API key
  pipishrimp login --provider groq   jump straight to the key step for one provider
  pipishrimp run \"add a --version flag\" --accept \"cargo test\"
                                     run a task headless; exit code 0 only if the command passes
  pipishrimp run \"summarize README.md\" --quiet > summary.txt
  pipishrimp run \"fix the bug\" --json | jq .type
  pipishrimp config show             show provider, model, base URL and whether a key is stored
  pipishrimp models                  list available models (newest first)
  pipishrimp config set model <id>   switch model (e.g. after one is retired)
  pipishrimp run \"audit the repo\" --orchestrate --worker-model <cheap-model>
                                     delegate to parallel worker agents on a cheaper model
  pipishrimp config set orchestrator on     persist orchestrator mode (also /orchestrate in the chat)
  pipishrimp config set worker-model explore <id>   worker model per role (or `default`)
  pipishrimp context                 list the AGENTS.md / CLAUDE.md files the agent would load here
  pipishrimp doctor                  check config, keychain, provider reachability and storage
  pipishrimp logout --provider groq  forget a saved key

Exit codes for `run`: 0 ok/accepted, 1 failed/rejected, 2 usage error.
Set PIPISHRIMP_VERBOSE=1 to see engine diagnostics on stderr.";

#[derive(Parser)]
#[command(
    name = "pipishrimp",
    version,
    about = "pipishrimp agent CLI: chat with a coding agent in your terminal, or run tasks headless",
    after_help = HELP_EXAMPLES
)]
struct Cli {
    /// Do not load AGENTS.md / CLAUDE.md project context (also PIPISHRIMP_NO_CONTEXT_FILES=1)
    #[arg(long, global = true)]
    no_context_files: bool,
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
enum Command {
    /// Run a task headless and exit (exit code reflects acceptance result)
    Run {
        prompt: String,
        /// Print each event as one JSON line on stdout
        #[arg(long)]
        json: bool,
        /// Command that must pass for the run to count as accepted (repeatable)
        #[arg(long = "accept", value_name = "CMD")]
        accept: Vec<String>,
        #[arg(long, value_enum, default_value = "allow-all")]
        permission_mode: PermissionModeArg,
        /// Provider id (see `pipishrimp login`); overrides saved config
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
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
    /// List the project context files (AGENTS.md / CLAUDE.md) that would be loaded here
    Context,
    /// Serve the core protocol over stdio for GUI clients
    Serve,
    /// Hidden: the chat UI against a scripted fake orchestrator core (no model, no network)
    #[command(name = "__demo-orchestrator", hide = true)]
    DemoOrchestrator,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Engine startup chatter (database paths, migrations) would corrupt the TUI
    // and pollute `run` output. Set this before the runtime spawns any threads.
    let verbose = std::env::var("PIPISHRIMP_VERBOSE").map(|v| v == "1").unwrap_or(false)
        || matches!(cli.command, Some(Command::Run { verbose: true, .. }));
    if matches!(cli.command, Some(Command::DemoOrchestrator)) {
        pipishrimp_cli::demo::prepare_env();
    }
    if verbose {
        std::env::set_var("PIPISHRIMP_VERBOSE", "1");
    } else {
        std::env::set_var("PIPISHRIMP_QUIET", "1");
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: could not start async runtime: {e}");
            return ExitCode::from(EXIT_FAILED as u8);
        }
    };
    ExitCode::from(rt.block_on(real_main(cli)) as u8)
}

async fn real_main(cli: Cli) -> i32 {
    pipishrimp_cli::session::set_context_files_disabled(cli.no_context_files);
    match cli.command {
        None => {
            let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
            report(async {
                let launcher = default_launcher()?;
                tui::run_tui(launcher.as_ref(), store).await
            })
            .await
        }
        Some(Command::Login { provider }) => login(provider).await,
        Some(Command::Config { action: None }) => login(None).await,
        Some(Command::Config { action: Some(ConfigCmd::Show) }) => {
            let store = secrets::default_store();
            match config::config_path() {
                Some(p) => cmds::config_show(&p, &|k| std::env::var(k).ok(), store.as_ref(), &mut std::io::stdout()),
                None => no_config_dir(),
            }
        }
        Some(Command::Config { action: Some(ConfigCmd::Set { field }) }) => {
            let Some(p) = config::config_path() else { return no_config_dir() };
            let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
            match field {
                SetCmd::Orchestrator { state } => {
                    let store = secrets::default_store();
                    let on = matches!(state, OnOff::On);
                    cmds::config_set_orchestrator(&p, &|k| std::env::var(k).ok(), store.as_ref(), on, &mut out, &mut err).await
                }
                SetCmd::WorkerModel { role, model } => cmds::config_set_worker_model(&p, &role, &model, &mut out, &mut err),
                SetCmd::Provider { id } => cmds::config_set_provider(&p, &id, &mut out, &mut err),
                SetCmd::Model { id } => {
                    let store = secrets::default_store();
                    cmds::config_set_model(&p, &|k| std::env::var(k).ok(), store.as_ref(), &id, &mut out, &mut err).await
                }
            }
        }
        Some(Command::Models { provider }) => {
            let store = secrets::default_store();
            let Some(p) = config::config_path() else { return no_config_dir() };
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
        Some(Command::Doctor) => {
            let store = secrets::default_store();
            let Some(p) = config::config_path() else { return no_config_dir() };
            let data = pipishrimp_engine::database::get_data_directory();
            cmds::doctor(&p, &|k| std::env::var(k).ok(), store.as_ref(), &data, &mut std::io::stdout()).await
        }
        Some(Command::Context) => {
            cmds::context(&pipishrimp_cli::session::ContextLoader::from_process(), &mut std::io::stdout())
        }
        Some(Command::Serve) => {
            // stdout carries the protocol; diagnostics go to stderr.
            report(async {
                pipishrimp_runtime::serve_engine(tokio::io::stdin(), tokio::io::stdout())
                    .await
                    .map_err(Into::into)
            })
            .await
        }
        Some(Command::DemoOrchestrator) => report(pipishrimp_cli::demo::run_demo()).await,
        Some(Command::Run {
            prompt, json, accept, permission_mode, provider, model, base_url, quiet, verbose, orchestrate, worker_model,
        }) => {
            if prompt.trim().is_empty() {
                eprintln!("error: prompt must not be empty");
                EXIT_USAGE
            } else {
                run(
                    prompt,
                    json,
                    accept,
                    permission_mode.into(),
                    Overrides { provider, model, base_url },
                    quiet,
                    verbose,
                    (orchestrate, worker_model),
                )
                .await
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
            eprintln!("error: unknown provider '{id}'; choose one of: {}", ids.join(", "));
            return EXIT_USAGE;
        }
        state::set_start_provider(&id);
    }
    let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
    report(tui::run_login(store)).await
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

async fn run(
    prompt: String,
    json: bool,
    accept: Vec<String>,
    permission_mode: PermissionMode,
    ov: Overrides,
    quiet: bool,
    verbose: bool,
    (orchestrate, worker_model): (bool, Option<String>),
) -> i32 {
    let store = secrets::default_store();
    let cfg = config::load().ok().flatten();
    let resolved = match resolve(&ov, cfg.as_ref(), &|k| std::env::var(k).ok(), store.as_ref()) {
        Ok(r) => r,
        Err(e @ (ResolveError::NotConfigured(_) | ResolveError::Invalid(_))) => {
            eprintln!("error: {e}");
            return EXIT_USAGE;
        }
    };
    let launcher = match default_launcher() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: {e}");
            return EXIT_FAILED;
        }
    };
    let transport = match launcher.launch() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: could not start core: {e}");
            return EXIT_FAILED;
        }
    };
    let (client, events) = Client::connect(transport);
    let opts = RunOptions {
        json,
        accept,
        resolved: Some(resolved),
        quiet,
        verbose,
        context: pipishrimp_cli::session::ContextLoader::from_process(),
        orchestrator: pipishrimp_cli::orchestrator::run_config(
            cfg.as_ref().and_then(|c| c.orchestrator.as_ref()),
            orchestrate,
            worker_model.as_deref(),
        ),
        ..RunOptions::new(prompt, permission_mode)
    };
    run_headless(client, events, opts, &mut std::io::stdout(), &mut std::io::stderr()).await
}
