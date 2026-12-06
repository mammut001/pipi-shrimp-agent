//! Locating and spawning the `pipishrimp serve` child process.

use std::path::{Path, PathBuf};
use tokio::process::Command;

pub const BIN_NAME: &str = if cfg!(windows) {
    "pipishrimp.exe"
} else {
    "pipishrimp"
};

/// A usable binary must exist and be non-empty (debug builds ship a 0-byte
/// placeholder sidecar so `tauri-build` is satisfied; see build.rs).
fn usable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Resolution order: `PIPISHRIMP_BIN`, bundled sidecar next to the app
/// executable, then `<repo>/src-tauri/target/{debug,release}/pipishrimp`.
pub fn resolve_binary() -> Result<PathBuf, String> {
    let mut tried = Vec::new();
    if let Some(p) = std::env::var_os("PIPISHRIMP_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if usable(&p) {
            return Ok(p);
        }
        tried.push(format!("PIPISHRIMP_BIN={}", p.display()));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    {
        // Tauri places externalBin next to the main executable, without the triple suffix.
        let p = dir.join(BIN_NAME);
        if usable(&p) {
            return Ok(p);
        }
        tried.push(p.display().to_string());
    }
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    let profiles: [&str; 2] = if cfg!(debug_assertions) {
        ["debug", "release"]
    } else {
        ["release", "debug"]
    };
    for profile in profiles {
        let p = target.join(profile).join(BIN_NAME);
        if usable(&p) {
            return Ok(p);
        }
        tried.push(p.display().to_string());
    }
    Err(format!(
        "pipishrimp binary not found (tried: {}). Run `cargo build -p pipishrimp-cli` in src-tauri or set PIPISHRIMP_BIN.",
        tried.join(", ")
    ))
}

/// The binary that should read the saved API key. macOS ties keychain access to the code
/// signature, so prefer the installed CLI (the one that stored the key) over the bundled
/// sidecar or a dev build, which would trigger a keychain prompt of their own.
pub fn resolve_keeper_binary() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("PIPISHRIMP_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if usable(&p) {
            return Ok(p);
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".cargo").join("bin"));
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    for d in dirs {
        let p = d.join(BIN_NAME);
        if usable(&p) {
            return Ok(p);
        }
    }
    // A development build must not fall back to an unsigned `target/debug` binary: macOS would ask
    // for keychain access again after every rebuild, at app start. Release bundles ship a signed sidecar.
    if cfg!(debug_assertions) {
        return Err(
            "no installed pipishrimp found (run tools/dev-install-cli.sh, or set PIPISHRIMP_BIN)"
                .to_string(),
        );
    }
    resolve_binary()
}

/// `pipishrimp serve` command (stdio is configured by the bridge).
pub fn serve_command() -> Result<Command, String> {
    let bin = resolve_binary()?;
    let mut cmd = Command::new(bin);
    cmd.arg("serve");
    // Plugin MCP servers (npx, uvx) are found the way a terminal finds them.
    if let Some(path) = super::login_path::core_path() {
        cmd.env("PATH", path);
    }
    Ok(cmd)
}

/// Piped stdio; the child is killed if its handle drops.
pub(crate) fn configure(cmd: &mut Command) {
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    no_console_window(cmd);
}

/// Windows: the CLI is a console program, and a window app that starts one gets a console
/// window for it. Hide it; what the core starts (plugin servers, commands) shares the hidden
/// console instead of opening windows of its own.
pub(crate) fn no_console_window(cmd: &mut Command) {
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = cmd;
}
