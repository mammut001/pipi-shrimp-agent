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
        let run = bin.join("run");
        std::fs::write(
            &run,
            format!("#!/bin/sh\nexec {} \"$@\"\n", shell_quote(cmd)),
        )
        .map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        "./bin/run".to_string()
    } else {
        cmd.clone()
    };
    let line = a.command.join(" ");
    let mut t = String::new();
    t.push_str(&format!(
        "[plugin]\nname = {}\nversion = \"1.0.0\"\ndescription = {}\n\n[compat]\npipishrimp = \">=0.1.0\"\nprotocol = 1\n\n",
        toml_str(&a.name),
        toml_str(&format!("MCP server added with `pipishrimp mcp add`: {line}"))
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

/// Generate the package and install it (replacing an earlier `mcp add` of the same name).
pub fn add(a: &McpAdd, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let paths = match crate::plugin_cmds::paths_or_err(err) {
        Ok(p) => p,
        Err(code) => return code,
    };
    let tmp =
        std::env::temp_dir().join(format!("pipishrimp-mcp-{}-{}", a.name, std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let dir = tmp.join(&a.name);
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
    let _ = std::fs::remove_dir_all(&tmp);
    if code == 0 {
        let _ = writeln!(
            out,
            "the server starts on the first message of a chat; its tools appear as {}__mcp__<tool>.\nmanage it with `pipishrimp plugin info|disable|remove {}`",
            a.name, a.name
        );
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
    }
}
