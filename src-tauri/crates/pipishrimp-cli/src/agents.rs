//! `pipishrimp agents`: which other coding-agent command lines this machine has.
//!
//! The table below was written from each tool's own `--help` (not from memory): how it takes one
//! prompt non-interactively, whether it can speak ACP, and how it lists its models. Detection only
//! looks for the executable on PATH and runs nothing; `--probe` additionally runs `<tool> --version`
//! (some tools update themselves when started, which is why it is opt-in).

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct KnownAgent {
    pub name: &'static str,
    /// The executable name looked up on PATH.
    pub binary: &'static str,
    /// How to run one prompt without the interactive UI.
    pub headless: &'static str,
    /// The argument that starts an ACP (Agent Client Protocol) server, if the tool has one.
    pub acp: Option<&'static str>,
    /// How the tool lists the models it can use, if it can.
    pub models: Option<&'static str>,
    /// The arguments for one prompt that may edit files and run commands without asking, `{prompt}`
    /// standing for the task. Only filled in for tools this was actually run with; `pipishrimp relay`
    /// refuses the others rather than guess flags that give a stranger write access.
    pub unattended: Option<&'static [&'static str]>,
}

pub const KNOWN: &[KnownAgent] = &[
    KnownAgent {
        name: "Claude Code",
        binary: "claude",
        headless: "claude -p <prompt>",
        acp: None,
        models: None,
        unattended: Some(&["-p", "{prompt}", "--permission-mode", "auto"]),
    },
    KnownAgent {
        name: "Antigravity",
        binary: "agy",
        headless: "agy -p <prompt>",
        acp: Some("agy acp"),
        models: Some("agy models"),
        unattended: Some(&["-p", "{prompt}", "--mode", "auto"]),
    },
    KnownAgent {
        name: "Command Code",
        binary: "cmd",
        headless: "cmd -p <prompt>",
        acp: Some("cmd acp"),
        models: Some("cmd --list-models"),
        unattended: None,
    },
    KnownAgent {
        name: "Grok",
        binary: "grok",
        headless: "grok -p <prompt>",
        acp: None,
        models: Some("grok models"),
        unattended: None,
    },
    KnownAgent {
        name: "opencode",
        binary: "opencode",
        headless: "opencode run <prompt>",
        acp: Some("opencode acp"),
        models: Some("opencode models"),
        unattended: None,
    },
    KnownAgent {
        name: "Cursor Agent",
        binary: "cursor-agent",
        headless: "cursor-agent -p <prompt>",
        acp: None,
        models: Some("cursor-agent models"),
        unattended: Some(&["-p", "{prompt}", "--force", "--sandbox", "enabled"]),
    },
    KnownAgent {
        name: "Qwen Code",
        binary: "qwen",
        headless: "qwen -p <prompt>",
        acp: None,
        models: None,
        unattended: None,
    },
    KnownAgent {
        name: "GitHub Copilot CLI",
        binary: "copilot",
        headless: "copilot -p <prompt>",
        acp: Some("copilot --acp"),
        models: None,
        unattended: None,
    },
];

pub struct Found {
    pub agent: &'static KnownAgent,
    pub path: PathBuf,
    pub version: Option<String>,
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The known agents whose executable is in one of the directories of `path_var`. Runs nothing.
pub fn scan(path_var: &OsStr) -> Vec<Found> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    KNOWN
        .iter()
        .filter_map(|agent| {
            let path = dirs
                .iter()
                .map(|d| d.join(agent.binary))
                .find(|p| is_executable(p))?;
            Some(Found {
                agent,
                path,
                version: None,
            })
        })
        .collect()
}

/// A command for an external agent: no stdin, and without the credentials and routing variables of the
/// session this process runs in (a child `claude` that inherited another agent's token answered 401).
pub fn clean_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command.stdin(Stdio::null());
    for (key, _) in std::env::vars() {
        if key.starts_with("ANTHROPIC_")
            || key.starts_with("CLAUDE")
            || key.starts_with("AI_AGENT")
            || key.starts_with("OPENAI_")
        {
            command.env_remove(key);
        }
    }
    command
}

/// `<tool> --version`, started like the relay starts external agents: no stdin, and without the
/// credentials and routing variables of whatever session this process runs in. Gives up after `limit`.
pub fn probe_version(path: &Path, limit: Duration) -> Option<String> {
    let mut command = clean_command(path);
    command
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait().ok()? {
            Some(_) => break,
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let out = child.wait_with_output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect())
}

pub fn render<W: Write>(w: &mut W, found: &[Found], probed: bool) -> std::io::Result<()> {
    if found.is_empty() {
        writeln!(w, "No other coding agent was found on PATH.")?;
    }
    for f in found {
        let version = match (&f.version, probed) {
            (Some(v), _) => format!("  {v}"),
            (None, true) => "  (version unknown)".to_string(),
            (None, false) => String::new(),
        };
        writeln!(w, "{:<20} {}{}", f.agent.name, f.path.display(), version)?;
        writeln!(w, "    one prompt:  {}", f.agent.headless)?;
        if let Some(acp) = f.agent.acp {
            writeln!(w, "    ACP server:  {acp}")?;
        }
        if let Some(models) = f.agent.models {
            writeln!(w, "    models:      {models}")?;
        }
    }
    let missing: Vec<&str> = KNOWN
        .iter()
        .filter(|a| !found.iter().any(|f| f.agent.binary == a.binary))
        .map(|a| a.binary)
        .collect();
    if !missing.is_empty() {
        writeln!(w, "\nNot found: {}", missing.join(", "))?;
    }
    if !probed && !found.is_empty() {
        writeln!(
            w,
            "(nothing was run; add --probe to ask each tool for its version)"
        )?;
    }
    Ok(())
}

pub fn render_json<W: Write>(w: &mut W, found: &[Found]) -> std::io::Result<()> {
    let items: Vec<serde_json::Value> = found
        .iter()
        .map(|f| {
            serde_json::json!({
                "name": f.agent.name, "binary": f.agent.binary, "path": f.path, "version": f.version,
                "headless": f.agent.headless, "acp": f.agent.acp, "models": f.agent.models,
            })
        })
        .collect();
    writeln!(
        w,
        "{}",
        serde_json::to_string_pretty(&items).unwrap_or_default()
    )
}

/// `pipishrimp agents [--probe] [--json]`
pub fn run<W: Write>(w: &mut W, path_var: &OsStr, probe: bool, json: bool) -> i32 {
    let mut found = scan(path_var);
    if probe {
        for f in &mut found {
            f.version = probe_version(&f.path, Duration::from_secs(8));
        }
    }
    let result = if json {
        render_json(w, &found)
    } else {
        render(w, &found, probe)
    };
    if result.is_ok() {
        0
    } else {
        1
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake(dir: &Path, name: &str, body: &str) {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn finds_only_known_executables_and_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        fake(dir.path(), "agy", &format!("touch {}", marker.display()));
        fake(dir.path(), "unrelated", "true");
        std::fs::write(dir.path().join("claude"), "not executable").unwrap();
        let found = scan(dir.path().as_os_str());
        assert_eq!(
            found.iter().map(|f| f.agent.binary).collect::<Vec<_>>(),
            vec!["agy"]
        );
        assert!(!marker.exists(), "scanning must not run the tool");
    }

    #[test]
    fn probe_reads_the_first_line_and_drops_session_credentials() {
        let dir = tempfile::tempdir().unwrap();
        fake(
            dir.path(),
            "agy",
            "echo \"v1.2.3 token=${ANTHROPIC_AUTH_TOKEN:-none}\"; echo second",
        );
        std::env::set_var("ANTHROPIC_AUTH_TOKEN", "secret");
        let version = probe_version(&dir.path().join("agy"), Duration::from_secs(5));
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        assert_eq!(version.as_deref(), Some("v1.2.3 token=none"));
    }

    #[test]
    fn probe_gives_up_on_a_tool_that_hangs() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), "agy", "sleep 5");
        assert_eq!(
            probe_version(&dir.path().join("agy"), Duration::from_millis(200)),
            None
        );
    }

    #[test]
    fn render_lists_what_was_found_and_what_was_not() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), "opencode", "true");
        let mut out = Vec::new();
        assert_eq!(run(&mut out, dir.path().as_os_str(), false, false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("opencode run <prompt>")
                && text.contains("opencode acp")
                && text.contains("Not found: claude")
        );
        assert!(text.contains("nothing was run"));
    }
}
