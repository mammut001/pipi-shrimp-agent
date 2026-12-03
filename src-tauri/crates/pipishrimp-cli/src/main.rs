use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use pipishrimp_cli::client::Client;
use pipishrimp_cli::headless::{run_headless, RunOptions, EXIT_FAILED, EXIT_USAGE};
use pipishrimp_cli::launcher::default_launcher;
use pipishrimp_cli::onboarding::resolve::{resolve, Overrides, ResolveError};
use pipishrimp_cli::onboarding::{config, secrets};
use pipishrimp_cli::tui;
use pipishrimp_protocol::PermissionMode;

#[derive(Parser)]
#[command(name = "pipishrimp", version, about = "pipishrimp agent CLI")]
struct Cli {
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
enum Command {
    /// Run a task headless and exit (exit code reflects acceptance result)
    Run {
        prompt: String,
        /// Print each event as one JSON line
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
    },
    /// Choose a provider and store its API key (also: `config`)
    #[command(alias = "config")]
    Login,
    /// Serve the core protocol over stdio for GUI clients
    Serve,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        None => {
            let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
            report(async {
                let launcher = default_launcher()?;
                tui::run_tui(launcher.as_ref(), store).await
            })
            .await
        }
        Some(Command::Login) => {
            let store: Arc<dyn secrets::SecretStore> = Arc::from(secrets::default_store());
            report(tui::run_login(store)).await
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
        Some(Command::Run { prompt, json, accept, permission_mode, provider, model, base_url }) => {
            if prompt.trim().is_empty() {
                eprintln!("error: prompt must not be empty");
                EXIT_USAGE
            } else {
                run(prompt, json, accept, permission_mode.into(), Overrides { provider, model, base_url }).await
            }
        }
    };
    ExitCode::from(code as u8)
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
    let opts = RunOptions { prompt, json, accept, permission_mode, resolved: Some(resolved) };
    run_headless(client, events, opts, &mut std::io::stdout(), &mut std::io::stderr()).await
}
