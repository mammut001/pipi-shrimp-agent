//! How the CLI obtains a connection to a core.
//!
//! * [`InProcessCoreLauncher`] (default): runs the engine-backed core on a
//!   tokio task in this process, connected through an in-memory duplex pipe.
//! * [`ChildCoreLauncher`]: spawns `<program> <args>` speaking NDJSON on stdio;
//!   selected when `PIPISHRIMP_CORE_CMD` is set (e.g. to test a remote core).

use crate::client::{ChildTransport, DuplexTransport, Transport};

pub trait CoreLauncher: Send + Sync {
    fn launch(&self) -> anyhow::Result<Box<dyn Transport>>;
}

/// Spawns a core as a child process speaking NDJSON on stdio.
pub struct ChildCoreLauncher {
    pub program: String,
    pub args: Vec<String>,
}

impl ChildCoreLauncher {
    /// `<current exe> serve`.
    pub fn self_serve() -> anyhow::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?.to_string_lossy().into_owned(),
            args: vec!["serve".into()],
        })
    }

    /// Parses `PIPISHRIMP_CORE_CMD` (whitespace-separated program + args).
    pub fn from_env() -> Option<Self> {
        let cmd = std::env::var("PIPISHRIMP_CORE_CMD").ok()?;
        let mut parts = cmd.split_whitespace().map(String::from);
        let program = parts.next()?;
        Some(Self {
            program,
            args: parts.collect(),
        })
    }
}

impl CoreLauncher for ChildCoreLauncher {
    fn launch(&self) -> anyhow::Result<Box<dyn Transport>> {
        Ok(Box::new(ChildTransport::spawn(&self.program, &self.args)?))
    }
}

/// Runs the real core in this process. Must be called inside a tokio runtime.
#[derive(Default)]
pub struct InProcessCoreLauncher;

impl CoreLauncher for InProcessCoreLauncher {
    fn launch(&self) -> anyhow::Result<Box<dyn Transport>> {
        let (client_end, server_end) = DuplexTransport::pair();
        let (sr, sw) = tokio::io::split(server_end);
        tokio::spawn(async move {
            if let Err(e) = pipishrimp_runtime::serve_engine(sr, sw).await {
                eprintln!("error: core stopped: {e}");
            }
        });
        Ok(Box::new(client_end))
    }
}

pub fn default_launcher() -> anyhow::Result<Box<dyn CoreLauncher>> {
    match ChildCoreLauncher::from_env() {
        Some(child) => Ok(Box::new(child)),
        None => Ok(Box::new(InProcessCoreLauncher)),
    }
}
