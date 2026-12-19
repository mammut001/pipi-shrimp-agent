//! MCP-server details for `plugin info` and `doctor`. Nothing here starts a process.

use pipishrimp_plugins::mcp::{is_secret_name, resolve_command};
use pipishrimp_plugins::supervisor::{self, log_path, ProcessState};
use pipishrimp_plugins::tool_provider::current_platform;
use pipishrimp_plugins::{Paths, PluginStatus};
use std::ffi::OsStr;
use std::io::Write;

/// `plugin info`: one block per declared MCP server with its state and log.
pub fn info_lines(paths: &Paths, s: &PluginStatus, out: &mut dyn Write) {
    let Some(m) = &s.manifest else { return };
    provider_info_lines(paths, s, out);
    if m.mcp_servers.is_empty() {
        return;
    }
    let live = supervisor::snapshot();
    for d in &m.mcp_servers {
        let _ = writeln!(out, "    mcp server: {} -> {}", d.name, d.command_line());
        let state = live
            .iter()
            .find(|l| l.plugin == s.name && l.name == d.name)
            .map(|l| match l.state {
                ProcessState::Running => format!("running (pid {})", l.pid.unwrap_or(0)),
                ProcessState::Failed => format!(
                    "failed: {}",
                    l.last_error
                        .clone()
                        .unwrap_or_else(|| "unknown error".into())
                ),
                ProcessState::NotStarted => "not started".to_string(),
            })
            .unwrap_or_else(|| "not started".to_string());
        let _ = writeln!(
            out,
            "      state:   {state} (servers start on first use in a session; one that stops is restarted on the next call, at most 3 times in 5 minutes, then it stays failed until a new session)"
        );
        let log = log_path(paths, &s.name, &d.name);
        let size = std::fs::metadata(&log).map(|m| m.len()).ok();
        let _ = writeln!(
            out,
            "      log:     {}{}",
            log.display(),
            match size {
                Some(n) => format!(" ({n} bytes)"),
                None => " (no output yet)".into(),
            }
        );
        let _ = writeln!(out, "      timeout: {}s per call", d.timeout_secs());
        if !d.tools.is_empty() {
            let names: Vec<&str> = d.tools.iter().map(|t| t.name.as_str()).collect();
            let _ = writeln!(
                out,
                "      declared tools: {} (any other tool is treated as not read-only, high risk)",
                names.join(", ")
            );
        }
    }
}

/// `plugin info`: one block per declared tool provider (state, log, session rights).
fn provider_info_lines(paths: &Paths, s: &PluginStatus, out: &mut dyn Write) {
    let Some(m) = &s.manifest else { return };
    let live = supervisor::snapshot();
    let platform = current_platform();
    for d in &m.tool_providers {
        let _ = writeln!(out, "    tool provider: {} -> {}", d.name, d.command_line());
        let state = live
            .iter()
            .find(|l| l.plugin == s.name && l.name == d.name)
            .map(|l| match l.state {
                ProcessState::Running => format!("running (pid {})", l.pid.unwrap_or(0)),
                ProcessState::Failed => format!(
                    "failed: {}",
                    l.last_error
                        .clone()
                        .unwrap_or_else(|| "unknown error".into())
                ),
                ProcessState::NotStarted => "not started".to_string(),
            })
            .unwrap_or_else(|| "not started".to_string());
        let _ = writeln!(
            out,
            "      state:   {state} (providers start at the first turn of a session; a crashed one is restarted, at most 3 times in 5 minutes, then it stays failed)"
        );
        if d.command.contains("{platform}") {
            let _ = writeln!(
                out,
                "      build:   {platform} -> {}",
                d.expanded_command(&platform)
            );
        }
        let log = log_path(paths, &s.name, &d.name);
        let size = std::fs::metadata(&log).map(|m| m.len()).ok();
        let _ = writeln!(
            out,
            "      log:     {}{}",
            log.display(),
            match size {
                Some(n) => format!(" ({n} bytes)"),
                None => " (no output yet)".into(),
            }
        );
        let _ = writeln!(
            out,
            "      tools:   namespace {}__<tool>, {}",
            s.name,
            if d.session_scoped {
                "visible only in sessions it starts"
            } else {
                "visible in every session"
            }
        );
        if d.may_create_sessions {
            let _ = writeln!(
                out,
                "      sessions: can start model sessions (tool calls go through the permission gate; max permission mode: {})",
                d.ceiling()
            );
        } else {
            let _ = writeln!(out, "      sessions: cannot start sessions");
        }
        match d.timeout_secs {
            Some(t) => {
                let _ = writeln!(out, "      timeout: {t}s per call");
            }
            None => {
                let _ = writeln!(out, "      timeout: core default per call");
            }
        }
        if !d.tools.is_empty() {
            let names: Vec<&str> = d.tools.iter().map(|t| t.name.as_str()).collect();
            let _ = writeln!(
                out,
                "      declared tools: {} (any other tool is treated as not read-only, high risk)",
                names.join(", ")
            );
        }
    }
}

/// `doctor`: for every enabled, otherwise valid plugin with tool providers, check that the
/// command resolves for this platform (packaged file present, executable, inside the package)
/// or is on PATH. Never starts anything.
pub fn check_providers(list: &[PluginStatus], path_var: Option<&OsStr>) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut total = 0;
    let platform = current_platform();
    for s in list.iter().filter(|s| s.enabled && s.problem.is_none()) {
        let Some(m) = &s.manifest else { continue };
        for d in &m.tool_providers {
            total += 1;
            let label = format!("provider {}/{}", s.name, d.name);
            match d.resolve(&s.dir, path_var, &platform) {
                Ok(p) => out.push(Finding {
                    level: Level::Pass,
                    label,
                    detail: format!("command resolves to {} ({platform})", p.display()),
                    fix: String::new(),
                }),
                Err(e) => out.push(Finding {
                    level: Level::Fail,
                    label,
                    detail: format!("{e:#}"),
                    fix: "fix the provider command or reinstall the plugin; the provider is skipped until it works".into(),
                }),
            }
        }
        let secretish: Vec<&str> = m
            .permissions
            .env
            .iter()
            .map(String::as_str)
            .filter(|k| is_secret_name(k))
            .collect();
        if !m.tool_providers.is_empty() && !secretish.is_empty() {
            out.push(Finding {
                level: Level::Warn,
                label: format!("provider {}", s.name),
                detail: format!(
                    "the plugin asks to receive credential-like environment variables: {}",
                    secretish.join(", ")
                ),
                fix: "only keep this plugin if you trust it with those values".into(),
            });
        }
    }
    if total > 0 {
        out.insert(
            0,
            Finding {
                level: Level::Pass,
                label: "tool providers".into(),
                detail: format!("{total} declared (doctor never starts them)"),
                fix: String::new(),
            },
        );
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub level: Level,
    pub label: String,
    pub detail: String,
    pub fix: String,
}

/// `doctor`: for every enabled, otherwise valid plugin with MCP servers, check that the
/// command resolves and (for packaged files) exists, is inside the package and executable.
pub fn check_servers(list: &[PluginStatus], path_var: Option<&OsStr>) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut total = 0;
    for s in list.iter().filter(|s| s.enabled && s.problem.is_none()) {
        let Some(m) = &s.manifest else { continue };
        for d in &m.mcp_servers {
            total += 1;
            let label = format!("mcp {}/{}", s.name, d.name);
            match resolve_command(d, &s.dir, path_var) {
                Ok(p) => out.push(Finding {
                    level: Level::Pass,
                    label,
                    detail: format!("command resolves to {}", p.display()),
                    fix: String::new(),
                }),
                Err(e) => out.push(Finding {
                    level: Level::Fail,
                    label,
                    detail: format!("{e:#}"),
                    fix: "fix the server command or reinstall the plugin; the server is skipped until it works".into(),
                }),
            }
        }
        let secretish: Vec<&str> = m
            .permissions
            .env
            .iter()
            .map(String::as_str)
            .filter(|k| is_secret_name(k))
            .collect();
        if !m.mcp_servers.is_empty() && !secretish.is_empty() {
            out.push(Finding {
                level: Level::Warn,
                label: format!("mcp {}", s.name),
                detail: format!(
                    "the plugin asks to receive credential-like environment variables: {}",
                    secretish.join(", ")
                ),
                fix: "only keep this plugin if you trust it with those values".into(),
            });
        }
    }
    if total > 0 {
        out.insert(
            0,
            Finding {
                level: Level::Pass,
                label: "mcp servers".into(),
                detail: format!("{total} declared (doctor never starts them)"),
                fix: String::new(),
            },
        );
    }
    out
}
