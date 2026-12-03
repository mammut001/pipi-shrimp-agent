//! How the CLI obtains a connection to a core.
//!
//! Today `pipishrimp serve` is a stub, so [`default_launcher`] only works when
//! `PIPISHRIMP_CORE_CMD` points at a working core. To wire the real core in:
//! implement [`CoreLauncher`] with an in-process server over
//! `DuplexTransport::pair()` (spawn the core's serve loop on the server end
//! on a tokio task, return `DuplexTransport` for the client end) and return it
//! from [`default_launcher`]; or keep the child launcher once `serve` is real.

use crate::client::{ChildTransport, Transport};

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

    /// Honours `PIPISHRIMP_CORE_CMD` (whitespace-separated program + args).
    pub fn from_env_or_self() -> anyhow::Result<Self> {
        if let Ok(cmd) = std::env::var("PIPISHRIMP_CORE_CMD") {
            let mut parts = cmd.split_whitespace().map(String::from);
            if let Some(program) = parts.next() {
                return Ok(Self { program, args: parts.collect() });
            }
        }
        Self::self_serve()
    }
}

impl CoreLauncher for ChildCoreLauncher {
    fn launch(&self) -> anyhow::Result<Box<dyn Transport>> {
        Ok(Box::new(ChildTransport::spawn(&self.program, &self.args)?))
    }
}

pub fn default_launcher() -> anyhow::Result<Box<dyn CoreLauncher>> {
    Ok(Box::new(ChildCoreLauncher::from_env_or_self()?))
}
