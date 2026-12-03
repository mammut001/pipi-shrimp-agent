# pipishrimp plugins

Plugins add **skills** (instructions the model can load on demand), **slash commands** (prompt
templates) and **MCP servers** (background processes whose tools the model can call) to the CLI.
There are no install scripts: installing only copies files. Skills and commands are prompt text only;
an MCP server is the one thing a plugin can run, and only when a session first needs it (see
"MCP server plugins" below). Design: `docs/design/plugins.md`.

## Quick start

```
pipishrimp plugin install ./docs-skills        # shows what it provides, asks y/N
pipishrimp plugin list
pipishrimp run "/review the auth module"       # headless: expands the plugin command
pipishrimp plugin disable docs-skills
pipishrimp plugin remove docs-skills
```

A complete example package lives in
`src-tauri/crates/pipishrimp-plugins/tests/fixtures/docs-skills/` (it is also the test fixture).

## Commands

| Command | What it does |
|---|---|
| `plugin install <dir> [--link] [--yes] [--force]` | Copy `<dir>` into `<data dir>/plugins/<name>/<version>/`. Always prints the consent summary (provides, declared permissions, "runs with your user permissions", prompt-text-only note) and asks `[y/N]`, also in turbo mode. `--yes` skips only the question. With no terminal on stdin and no `--yes` it refuses (exit 2). `--link` symlinks instead of copying (development; not checksum-checked). Re-installing the same version needs `--force`. |
| `plugin list` | Table: NAME, VERSION, ENABLED, PROVIDES, SOURCE; problems are listed below it. |
| `plugin info <name>` | Manifest summary, status, declared permissions. |
| `plugin enable <name>` / `disable <name>` | Toggle in `plugins.toml`. |
| `plugin remove <name>` | Delete the plugin directory and its state/lock entries; nothing else. |
| `--no-plugins` (global) or `PIPISHRIMP_NO_PLUGINS=1` | Load no plugins for this run: no skills, no commands, no `load_skill`. |

State: `<config dir>/plugins.toml` (enabled flag, pinned version) and `plugins.lock` (name, version, sha256 of
the packaged files, source path). Directories honour `PIPISHRIMP_CONFIG_DIR` and `PIPI_SHRIMP_DATA_DIR`.
At every start the installed files are checked against `plugins.lock`; a plugin that was modified after
install is skipped with a warning (`pipishrimp doctor` shows it). Changes apply the next time `pipishrimp`
starts.

## Package layout

```
docs-skills/
  plugin.toml
  skills/docs-guide/SKILL.md
  commands/review.md
  README.md
```

`plugin.toml`:

```toml
[plugin]
name        = "docs-skills"        # ^[a-z0-9][a-z0-9-]{0,63}$
version     = "1.0.0"              # semver
description = "Documentation writing skill and a /review prompt"

[compat]                           # optional
pipishrimp = ">=0.0.1"             # semver range for the CLI version
protocol   = 1

[[skills]]
path = "skills/docs-guide"         # directory containing SKILL.md

[[commands]]
name = "review"                    # becomes /review; ^[a-z][a-z0-9-]{0,31}$
file = "commands/review.md"

[permissions]                      # optional; shown at install, not enforced in this version
fs_read  = ["{workdir}"]
network  = []
exec     = false
```

`[[mcp_servers]]` is described below. `[[tool_providers]]` is reserved for a later version and is rejected
with "not supported in this version".

`skills/docs-guide/SKILL.md` (same format as the desktop app's skills):

```markdown
---
name: docs-guide
description: How to write clear project documentation (README, guides, changelogs)
---

# Documentation guide
...
```

`commands/review.md` (frontmatter is optional):

```markdown
---
description: Review code or docs for clarity and correctness
argument-hint: <file or topic>
---
Review the following in {{workdir}}: {{args}}
```

## How it behaves

- **Skills.** The system prompt lists enabled skills as `name: description` (capped), marked as third-party
  text that cannot grant permissions. The model calls `load_skill {name}` to read one (`plugin:name` if two
  plugins use the same name). `load_skill` accepts only a name, never a path, and returns the SKILL.md text
  without frontmatter. Limitation: other files in a skill directory are not reachable in v1, so keep skills
  self-contained.
- **Commands.** `pipishrimp run "/review the auth module"` prints `command: /review (plugin docs-skills)` on
  stderr and sends the expanded template. `{{args}}` is replaced by the rest of the line (inserted as text,
  never re-expanded), `{{workdir}}` by the working directory. If the template has no `{{args}}`, arguments are
  appended as `Arguments: ...`. Unknown slash input is sent as plain text.
- **Names.** A plugin command may not use a built-in command name (`/help`, `/model`, `/compact`, ...). If two
  plugins define the same name, only `/plugin:name` works for both and `pipishrimp doctor` reports it.
- **Limits.** Manifest 64 KiB; each SKILL.md and command file 256 KiB; package 10 MiB and 200 files; no
  symlinks, `..` or absolute paths inside a package.

## MCP server plugins

A plugin can ship [MCP](https://modelcontextprotocol.io) servers. Each `[[mcp_servers]]` entry:

```toml
[[mcp_servers]]
name    = "tools"                       # ^[a-z0-9][a-z0-9-]{0,31}$, unique in the plugin
command = "./bin/server.py"             # a path inside the package, or a bare name found on PATH (e.g. "npx")
args    = ["--workdir", "{workdir}"]    # at most 32 args of at most 1024 characters
env     = { ECHO_GREETING = "hi" }      # at most 32 literal variables
timeout_secs = 5                        # per call, 1..=300 (default 60)
tools = [                               # what you claim about the server's tools (see below)
  { name = "echo", read_only = true, risk = "low" },
  { name = "write_note", risk = "medium" },
]
```

- `command` is either a bare executable name (looked up on `PATH`, never through a shell) or a path **relative
  to the package** (contains a `/`, e.g. `./bin/server.py`). A packaged file must exist, be executable, and stay
  inside the package: no `..`, no absolute path, no symlinks. The process is exec'd directly with the given args.
- `{workdir}` (the session's working directory) and `{plugin_dir}` (the installed package) are replaced in `args`
  and `env` values only. Other braces are left alone.
- **When it runs.** Installing and `plugin info` / `doctor` never start anything. The first model turn of a session
  starts the servers of enabled plugins (the model needs their tool list) and `--no-plugins` starts none. Servers
  stop when the CLI exits (graceful, then the whole process group is killed, so children never outlive it).
- **Environment.** The server starts from an empty environment: only `PATH HOME LANG LC_ALL TERM TMPDIR`, the
  manifest's `env`, and the parent variables listed in `permissions.env` are passed. API keys, tokens and other
  secrets (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*PASSWORD*`, `AWS_*`, `ANTHROPIC_*`, `OPENAI_*`, ...) reach it only if the
  plugin lists them in `permissions.env`, which `doctor` flags. The working directory is the session directory.
- **Tools.** Each tool appears to the model as `<plugin>__<server>__<tool>` (letters, digits, `_` and `-`, at most
  64 characters; a name that was shortened or collides gets an 8-character hash suffix). It can never replace a
  built-in tool. Every call goes through the normal permission prompt. What the manifest claims is clamped: a tool
  that is not listed in `tools`, or not declared `read_only = true`, is not read-only; unlisted tools are high risk
  and any not-read-only tool is at least medium. Descriptions are cut to 1 KiB, schemas must be object schemas of at
  most 16 KiB (others are dropped), and results are capped at 64 KiB and shown to the model as untrusted data.
- **Failures.** A crashed server is restarted on the next call, at most 3 times within 5 minutes; after that it is
  `failed` for the rest of the session: its tools answer with a clear error, and one notice is printed (stderr in
  `run`, the status line in the TUI). Per-call timeouts stop and restart the server. Cancelling a turn abandons the
  call without restarting it.
- **Logs.** The server's stderr goes to `<data dir>/plugins/<plugin>/logs/<server>.log` (1 MiB, 2 old files kept).
- **Look.** `pipishrimp plugin info <name>` shows each server, its state (not started / running / failed), the log
  path and timeout; `pipishrimp doctor` checks that each command resolves and each packaged file is present and
  executable. Neither starts a process. `plugin enable` / `plugin disable` take effect the next time pipishrimp
  starts; a failed server is tried again then.

Example (also the test fixture): `src-tauri/crates/pipishrimp-plugins/tests/fixtures/echo-mcp/`, a plugin whose
server is one python3 script speaking the MCP stdio protocol:

```
pipishrimp plugin install ./echo-mcp     # lists the server and says it starts a background process
pipishrimp plugin info echo-mcp
pipishrimp run "use the echo tool to say hi" --permission-mode allow-read-only
```

## Trust

Plugin text is added to the model's instructions, so install only plugins you trust. The permissions block is
what the author says the plugin needs; it is shown, **not enforced**. Plugins are not sandboxed (a project decision):
an MCP server runs with your user permissions and can do anything you can, apart from the environment variables and
tool-call permission prompts described above. Install only plugins you would be willing to run as a program.

## Exit codes

`plugin ...`: 0 ok, 1 failed or declined, 2 usage error (including refusing to install without confirmation on
a non-interactive stdin). `run`: 0 ok/accepted, 1 failed/rejected, 2 usage error.
