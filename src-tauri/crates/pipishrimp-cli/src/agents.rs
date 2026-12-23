//! `pipishrimp agents`: which other coding-agent command lines this machine has. The table and the
//! detection live in `pipishrimp_core::external`; this is the listing.

pub use pipishrimp_core::external::{probe_version, scan, Found, KnownAgent, KNOWN};
use std::ffi::OsStr;
use std::io::Write;
use std::time::Duration;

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
        if f.agent.unattended.is_some() {
            writeln!(w, "    relay:       yes, --chain {}", f.agent.binary)?;
        } else {
            writeln!(w, "    relay:       not supported")?;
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
    if found.iter().any(|f| f.agent.unattended.is_some()) {
        writeln!(
            w,
            "Being listed does not mean signed in; relay uses each tool's own login."
        )?;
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
                "relay": f.agent.unattended.is_some(),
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
    use std::path::Path;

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
                && text.contains("    relay:       not supported")
                && text.contains("Not found: claude")
        );
        assert!(!text.contains("signed in"));
        assert!(text.contains("nothing was run"));
    }

    #[test]
    fn render_reports_relay_support_in_text_and_json() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), "claude", "true");
        fake(dir.path(), "opencode", "true");

        let mut out = Vec::new();
        assert_eq!(run(&mut out, dir.path().as_os_str(), false, false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("    relay:       yes, --chain claude"));
        assert!(text.contains("    relay:       not supported"));
        let signin = text
            .find("Being listed does not mean signed in; relay uses each tool's own login.")
            .expect("sign-in note missing when a relay-usable agent was found");
        let nothing_run = text.find("(nothing was run").unwrap();
        assert!(signin < nothing_run);

        let mut out = Vec::new();
        assert_eq!(run(&mut out, dir.path().as_os_str(), false, true), 0);
        let items: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(items.len(), 2);
        let claude = items.iter().find(|v| v["binary"] == "claude").unwrap();
        let opencode = items.iter().find(|v| v["binary"] == "opencode").unwrap();
        assert_eq!(claude["relay"], true);
        assert_eq!(opencode["relay"], false);
    }
}
