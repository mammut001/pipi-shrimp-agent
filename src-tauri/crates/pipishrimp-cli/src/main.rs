use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "pipishrimp", version, about = "pipishrimp agent CLI")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run a task headless and exit (exit code reflects acceptance result)
    Run {
        prompt: String,
        #[arg(long)]
        json: bool,
        #[arg(long = "accept")]
        accept: Vec<String>,
    },
    /// Serve the core protocol over stdio for GUI clients
    Serve,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => println!("pipishrimp TUI: not implemented yet"),
        Some(Command::Run { .. }) => println!("pipishrimp run: not implemented yet"),
        Some(Command::Serve) => println!("pipishrimp serve: not implemented yet"),
    }
    Ok(())
}
