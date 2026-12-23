//! `pipishrimp mcp add <name> -- <command> [args...]`: use an MCP server without writing a plugin.
//! It generates a one-server plugin package (in a temporary folder) and installs it like any
//! plugin, so permissions, logs, `plugin info/disable/remove` and `doctor` all apply.

use std::io::Write;
use std::path::Path;

pub struct McpAdd {
    pub name: String,
    pub command: Vec<String>,
    /// `-e KEY=VALUE`: literal variables for the server (kept in the installed manifest).
    pub env: Vec<String>,
    /// `--pass-env KEY`: variables passed through from your environment when it starts.
    pub pass_env: Vec<String>,
    pub timeout_secs: u64,
}

fn valid_name(n: &str) -> bool {
    let mut c = n.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit())
        && n.len() <= 32
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '-')
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// The package: `plugin.toml`, plus `bin/run` when the command is a path (the manifest only
/// takes a bare command name or a file inside the package).
pub fn write_package(a: &McpAdd, dir: &Path) -> Result<(), String> {
    if !valid_name(&a.name) {
        return Err(format!(
            "'{}' is not a valid name: lowercase letters, digits and -, at most 32",
            a.name
        ));
    }
    let Some((cmd, args)) = a.command.split_first() else {
        return Err("give the server's command after --, e.g. `pipishrimp mcp add github -- npx -y @modelcontextprotocol/server-github`".into());
    };
    for k in &a.pass_env {
        let b = k.as_bytes();
        let ok = !b.is_empty()
            && b.len() <= 64
            && (b[0].is_ascii_alphabetic() || b[0] == b'_')
            && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_');
        if !ok {
            return Err(format!(
                "--pass-env {k}: not a variable name (letters, digits and _, not starting with a digit)"
            ));
        }
    }
    let mut env_lines = Vec::new();
    for kv in &a.env {
        let Some((k, v)) = kv.split_once('=') else {
            return Err(format!("-e {kv}: use KEY=VALUE"));
        };
        env_lines.push(format!("{} = {}", k.trim(), toml_str(v)));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let command = if cmd.contains('/') || cmd.contains('\\') {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
        let (file, body) = if cfg!(windows) {
            (
                "run.cmd",
                format!("@echo off\r\n\"{}\" %*\r\n", cmd.replace('"', "")),
            )
        } else {
            (
                "run",
                format!("#!/bin/sh\nexec {} \"$@\"\n", shell_quote(cmd)),
            )
        };
        let run = bin.join(file);
        std::fs::write(&run, body).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        format!("./bin/{file}")
    } else {
        cmd.clone()
    };
    let line = a.command.join(" ");
    let mut t = String::new();
    t.push_str(&format!(
        "[plugin]\nname = {}\nversion = \"1.0.0\"\ndescription = {}\n\n[compat]\npipishrimp = \">=0.1.0\"\nprotocol = 1\n\n",
        toml_str(&a.name),
        toml_str(&format!("{MADE_BY}: {line}"))
    ));
    t.push_str(&format!(
        "[[mcp_servers]]\nname = \"mcp\"\ncommand = {}\nargs = [{}]\ntimeout_secs = {}\n",
        toml_str(&command),
        args.iter()
            .map(|x| toml_str(x))
            .collect::<Vec<_>>()
            .join(", "),
        a.timeout_secs.clamp(1, 300)
    ));
    if !env_lines.is_empty() {
        t.push_str(&format!("env = {{ {} }}\n", env_lines.join(", ")));
    }
    t.push_str(&format!(
        "\n[permissions]\nexec = true\nenv = [{}]\n",
        a.pass_env
            .iter()
            .map(|x| toml_str(x))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    std::fs::write(dir.join("plugin.toml"), t).map_err(|e| e.to_string())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The marker in the description of a plugin made by `mcp add` (only those are replaced).
const MADE_BY: &str = "MCP server added with `pipishrimp mcp add`";

/// A path given to `mcp add` relative to where it ran, made absolute: the server later starts
/// in each session's folder, where a relative path would point somewhere else.
fn absolute(cmd: &str) -> Result<String, String> {
    let p = Path::new(cmd);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?.join(p)
    };
    std::fs::canonicalize(&abs)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| format!("{cmd}: {e}"))
}

/// Arguments after the command that name a file in `cwd` by a relative path. They are passed
/// on as typed (some are meant per project), but `python3 server.py` only works in this folder.
fn relative_file_args<'a>(command: &'a [String], cwd: &Path) -> Vec<&'a str> {
    command
        .iter()
        .skip(1)
        .map(String::as_str)
        .filter(|x| !x.starts_with('-') && !Path::new(x).is_absolute() && cwd.join(x).is_file())
        .collect()
}

/// `--pass-env` credentials that have no value here: not exported, not given with `-e`, not
/// stored with `plugin env`.
fn unset_secrets<'a>(
    a: &'a McpAdd,
    stored: &std::collections::BTreeMap<String, String>,
    is_set: &dyn Fn(&str) -> bool,
) -> Vec<&'a str> {
    a.pass_env
        .iter()
        .map(String::as_str)
        .filter(|k| {
            pipishrimp_plugins::mcp::is_secret_name(k)
                && !is_set(k)
                && !stored.contains_key(*k)
                && !a
                    .env
                    .iter()
                    .any(|e| e.split_once('=').is_some_and(|(n, _)| n == *k))
        })
        .collect()
}

/// Generate the package and install it (replacing an earlier `mcp add` of the same name).
pub fn add(a: &McpAdd, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let paths = match crate::plugin_cmds::paths_or_err(err) {
        Ok(p) => p,
        Err(code) => return code,
    };
    // Never replace a plugin that `mcp add` did not make.
    if let Some(existing) = pipishrimp_plugins::inspect_all(&paths, crate::plugin_cmds::CLI_VERSION)
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.name == a.name)
    {
        let ours = existing
            .manifest
            .as_ref()
            .is_some_and(|m| m.plugin.description.starts_with(MADE_BY));
        if !ours {
            let _ = writeln!(
                err,
                "error: a plugin named '{}' is already installed (from {}); pick another name, or `pipishrimp plugin remove {}` first",
                a.name, existing.source, a.name
            );
            return 1;
        }
    }
    let mut command = a.command.clone();
    if let Some(cmd) = command.first_mut() {
        if cmd.contains('/') || cmd.contains('\\') {
            match absolute(cmd) {
                Ok(abs) => *cmd = abs,
                Err(e) => {
                    let _ = writeln!(err, "error: {e}");
                    return 2;
                }
            }
        }
    }
    let a = &McpAdd {
        name: a.name.clone(),
        command,
        env: a.env.clone(),
        pass_env: a.pass_env.clone(),
        timeout_secs: a.timeout_secs,
    };
    // A private folder of its own (not a predictable name in the shared temp dir).
    let tmp = match tempfile::Builder::new().prefix("pipishrimp-mcp-").tempdir() {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return 1;
        }
    };
    let dir = tmp.path().join(&a.name);
    if let Err(e) = write_package(a, &dir) {
        let _ = writeln!(err, "error: {e}");
        return 2;
    }
    let code = crate::plugin_cmds::install_cmd(
        &paths,
        &dir,
        (false, true, true),
        false,
        &mut std::io::empty(),
        out,
        err,
    );
    drop(tmp);
    if code == 0 {
        let _ = writeln!(
            out,
            "the server starts on the first message of a chat; its tools appear as {}__mcp__<tool>.\nmanage it with `pipishrimp plugin info|disable|remove {}`",
            a.name, a.name
        );
        let cwd = std::env::current_dir().unwrap_or_default();
        for f in relative_file_args(&a.command, &cwd) {
            let _ = writeln!(
                out,
                "warning: `{f}` is a file in this folder, but the server starts in each chat's folder, where that path will not be found. If it should always be this file, run `mcp add` again with {}",
                cwd.join(f).display()
            );
        }
        let stored = pipishrimp_plugins::state::load_state(&paths)
            .ok()
            .and_then(|s| s.plugins.get(&a.name).map(|p| p.env.clone()))
            .unwrap_or_default();
        for k in unset_secrets(a, &stored, &|k| std::env::var_os(k).is_some()) {
            let _ = writeln!(
                out,
                "warning: {k} is not set, so the server starts without it. Export it, or store it with `pipishrimp plugin env {} {k}=...` (needed for the desktop app, which does not read your shell profile)",
                a.name
            );
        }
        if !a.env.is_empty() {
            let _ = writeln!(
                out,
                "note: -e values are stored in the installed plugin.toml; for secrets prefer --pass-env KEY"
            );
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_of(cmd: &[&str]) -> McpAdd {
        McpAdd {
            name: "github".into(),
            command: cmd.iter().map(|s| s.to_string()).collect(),
            env: vec!["GITHUB_HOST=github.com".into()],
            pass_env: vec!["GITHUB_TOKEN".into()],
            timeout_secs: 60,
        }
    }

    #[test]
    fn a_package_the_plugin_loader_accepts() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("github");
        write_package(
            &add_of(&["npx", "-y", "@modelcontextprotocol/server-github"]),
            &dir,
        )
        .unwrap();
        let m = pipishrimp_plugins::manifest::Manifest::load(&dir).unwrap();
        assert_eq!(m.plugin.name, "github");
        let s = &m.mcp_servers[0];
        assert_eq!(s.command, "npx");
        assert_eq!(s.args, ["-y", "@modelcontextprotocol/server-github"]);
        assert_eq!(
            s.env.get("GITHUB_HOST").map(String::as_str),
            Some("github.com")
        );
        assert_eq!(m.permissions.env, ["GITHUB_TOKEN"]);
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_command_gets_a_wrapper_inside_the_package() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("github");
        write_package(&add_of(&["/opt/my server/bin/mcp", "--stdio"]), &dir).unwrap();
        let m = pipishrimp_plugins::manifest::Manifest::load(&dir).unwrap();
        assert_eq!(m.mcp_servers[0].command, "./bin/run");
        let run = std::fs::read_to_string(dir.join("bin/run")).unwrap();
        assert_eq!(run, "#!/bin/sh\nexec '/opt/my server/bin/mcp' \"$@\"\n");
    }

    #[test]
    fn relative_file_arguments_are_noticed() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("srv.py"), "").unwrap();
        std::fs::create_dir(d.path().join("data")).unwrap();
        let abs = d.path().join("srv.py").to_string_lossy().into_owned();
        let a = add_of(&["python3", "-u", "srv.py", "data", "missing.py", &abs]);
        assert_eq!(relative_file_args(&a.command, d.path()), ["srv.py"]);
        let a = add_of(&["srv.py"]);
        assert!(relative_file_args(&a.command, d.path()).is_empty());
    }

    #[test]
    fn unset_credentials_are_named() {
        let mut a = add_of(&["npx"]);
        a.pass_env = vec!["GITHUB_TOKEN".into(), "OPTIONAL_SETTING".into()];
        let mut stored = std::collections::BTreeMap::new();
        assert_eq!(unset_secrets(&a, &stored, &|_| false), ["GITHUB_TOKEN"]);
        assert!(unset_secrets(&a, &stored, &|_| true).is_empty());
        stored.insert("GITHUB_TOKEN".to_string(), "x".to_string());
        assert!(unset_secrets(&a, &stored, &|_| false).is_empty());
    }

    #[test]
    fn bad_input_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let mut a = add_of(&["npx"]);
        a.name = "Bad Name".into();
        assert!(write_package(&a, &d.path().join("x")).is_err());
        let mut a = add_of(&[]);
        a.name = "ok".into();
        assert!(write_package(&a, &d.path().join("y"))
            .unwrap_err()
            .contains("after --"));
        let mut a = add_of(&["npx"]);
        a.env = vec!["NOEQUALS".into()];
        assert!(write_package(&a, &d.path().join("z")).is_err());
        let mut a = add_of(&["npx"]);
        a.pass_env = vec!["1BAD".into()];
        assert!(write_package(&a, &d.path().join("w"))
            .unwrap_err()
            .contains("--pass-env"));
    }
}
