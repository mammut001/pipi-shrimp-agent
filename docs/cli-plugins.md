# pipishrimp plugins

Plugins add **skills** (instructions the model can load on demand), **slash commands** (prompt
templates), **MCP servers** (background processes whose tools the model can call) and **tool
providers** (a program that talks to pipishrimp over its stdio, offers tools and can drive sessions) to
the CLI. There are no install scripts: installing only copies files. Skills and commands are prompt text
only; MCP servers and tool providers are the things a plugin can run, and only when a session first needs
them (see "MCP server plugins" and "Tool provider plugins" below). Plugins can be installed from a local directory or from a **registry**
(a static `index.json` plus packages). Design: `docs/design/plugins.md`.

## Quick start

```
pipishrimp plugin search                       # browse the registry
pipishrimp plugin install docs-skills          # from the registry: shows what it provides, asks y/N
pipishrimp plugin update --check               # which installed plugins have a newer version?
pipishrimp plugin install ./docs-skills        # or from a local directory
pipishrimp plugin list
pipishrimp run "/review the auth module"       # headless: expands the plugin command
pipishrimp plugin disable docs-skills
pipishrimp plugin remove docs-skills
```

A complete example package lives in
`src-tauri/crates/pipishrimp-plugins/tests/fixtures/docs-skills/` (it is also the test fixture).

## Your own slash commands (no plugin)

A Markdown file is a slash command, no manifest or install needed:

- `commands/<name>.md` in the pipishrimp config folder (`~/Library/Application Support/pipishrimp/` on macOS,
  `~/.config/pipishrimp/` on Linux, or `$PIPISHRIMP_CONFIG_DIR`; next to `config.toml`): yours, in every folder.
- `.pipishrimp/commands/<name>.md` in the working folder: the project's (commit it to share it). It wins over a
  personal command of the same name.

```markdown
---
description: Review a change for bugs
argument-hint: <path or branch>
---
Review $ARGUMENTS for correctness bugs. Read the surrounding code first and list each finding with file:line.
```

`/review src/auth.rs` then sends the body with `$ARGUMENTS` (or `{{args}}`) replaced; `{{workdir}}` is the working
folder. Without a placeholder the arguments are appended. Names use lowercase letters, digits, `-` and `_` and may
not shadow a built-in command. They work in the chat (Tab completes them), in `pipishrimp run "/review ..."` and in
the desktop app. The files are prompt text only: nothing in them is executed. `--no-plugins` turns them off too.

## Commands

| Command | What it does |
|---|---|
| `plugin install <name>[@version] [--yes] [--force]` | Install from the registry: resolve the highest version compatible with this CLI and protocol (or the named one), download, verify the sha256 from the index (a mismatch aborts before anything is extracted), cross-check the package's `plugin.toml` against the index entry, then the same consent summary and `[y/N]` as a local install. If `<name>` is also an existing directory, the directory wins (a note says so). |
| `plugin search [term]` | Table of registry plugins: NAME, LATEST (highest compatible version), INSTALLED (your version or `-`), DESCRIPTION. `term` matches name, description and keywords. |
| `plugin info <name>` | For an installed plugin: manifest summary, status, signature status (`verified by trusted key 'x' when it was installed`, or not verified), declared permissions, and (when it came from the registry) the registry's versions, compatibility and whether each lists a signature. For a plugin that is not installed: the registry entry (provides, permissions, versions, compat). |
| `plugin update [name] [--check] [--yes]` | Compare installed registry plugins with the registry. `--check` only prints. An update whose declared permissions are **identical** proceeds after a one-line notice (also without a terminal); an update that **changes permissions** prints a permission diff and asks, also in turbo mode (`--yes` skips only the question; without a terminal and without `--yes` it refuses, exit 2). An update that **loses or changes its signature** (the installed version was verified, the new one is unsigned or signed by another key) is never silent and `--yes` does not bypass it: only an interactive `y` accepts it, otherwise it is refused (exit 2). The old version stays until the new one is verified and active; any failure restores the previous state. A disabled plugin stays disabled. Plugins installed from a local directory or `--link` are skipped. A broken or incompatible installed copy is updated like any other when a newer compatible version exists; otherwise the output says how to reinstall it. |
| `plugin refresh` | Fetch the registry index now and update the cache. |
| `plugin pack <dir> [--out <dir>] [--base-url <url>] [--index <file>] [--signature <file.minisig>]` | Validate a plugin and write a deterministic `<name>-<version>.tar.gz` (sorted entries, fixed mtimes and ownership, so the same sources always give the same bytes), print its sha256 and the registry entry JSON; `--index` merges the entry into an `index.json`; `--signature` embeds an existing minisign signature in the entry. Without it, `pack` prints how to sign the archive. For maintainers; see "Publishing" and "Signatures". |
| `plugin trust add <id> <public-key-or-file> [--comment ..]` / `trust list` / `trust remove <id>` | Manage the minisign public keys whose signatures you trust (`[plugins] trusted_keys` in `config.toml`); see "Signatures". Only ids, comments and short fingerprints are ever printed. |
| `plugin install <dir> [--link] [--yes] [--force]` | Copy `<dir>` into `<data dir>/plugins/<name>/<version>/`. Always prints the consent summary (provides, declared permissions, "runs with your user permissions", prompt-text-only note) and asks `[y/N]`, also in turbo mode. `--yes` skips only the question. With no terminal on stdin and no `--yes` it refuses (exit 2). `--link` symlinks instead of copying (development; not checksum-checked). Re-installing the same version needs `--force`. Finder's `.DS_Store` files are not copied and do not count as a change. |
| `plugin list` | Table: NAME, VERSION, ENABLED, PROVIDES, SOURCE; problems are listed below it. |
| `plugin info <name>` | Manifest summary, status, declared permissions. |
| `plugin enable <name>` / `disable <name>` | Toggle in `plugins.toml`. |
| `plugin env <name> [KEY=VALUE ...] [--unset KEY]` | Show or set values for variables the plugin's `permissions.env` lists (others are refused), kept in `plugins.toml` (`[plugins.<name>.env]`, kept across updates) and used instead of the parent's from the next turn on: `plugin env browser PLAYWRIGHT_MCP_BROWSER=msedge`. Values of credential-like names (`*_TOKEN`, `*_KEY`, ...) are not printed, here or by `plugin info`; on unix `plugins.toml` is readable by you only. |
| `plugin remove <name>` | Delete the plugin directory and its state/lock entries; nothing else. |
| `--no-plugins` (global) or `PIPISHRIMP_NO_PLUGINS=1` | Load no plugins for this run: no skills, no commands, no `load_skill`. |
| `--offline` (global) or `PIPISHRIMP_OFFLINE=1` | Plugin commands never touch the network: the registry index comes from the cache only, packages can only come from a local registry. |

### Where the registry is

In order: env `PIPISHRIMP_PLUGIN_INDEX`, then `config.toml`, then the built-in default: this repository's
`packaging/plugin-registry` on `main`
(`https://raw.githubusercontent.com/mammut001/pipi-shrimp-agent/main/packaging/plugin-registry/index.json`).
A plugin is published by merging its package and index entry to `main`.

```toml
# config.toml
[plugins]
registry = "https://example.org/pipishrimp/index.json"   # https URL, file path, or file:// URL
```

A local directory registry works the same way (`PIPISHRIMP_PLUGIN_INDEX=/path/to/registry/index.json`);
its package URLs may be relative to the index. The CLI fetches **only** when you run `plugin search`,
`install <name>`, `update` or `refresh`, or when you accept an install offer in the chat; never at
startup and never in the background. The index is cached for 24 hours in
`<data dir>/plugins/.cache/index.json`; when the registry is unreachable (or with `--offline`) a stale
cache is used with a notice. Remote sources must be https (plain `http://` is refused unless
`PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES=1`, meant for local testing), redirects are limited to 5 and
must stay on https, the index is capped at 1 MiB and a package at 10 MiB, and requests carry only a
generic `User-Agent: pipishrimp/<version>`. Local registries (paths, `file://`) are read directly, not
cached.

### Install offers in the chat

If you type a slash command the CLI does not know but that a known plugin provides, for example
`/review` with `docs-skills` not installed, the chat answers with one line:

```
/review comes from the "docs-skills" plugin (not installed). Install it? [y/N]
```

`y` fetches that plugin's registry entry in the background and shows the full consent summary
(version, source, what it provides, declared permissions, "runs with your user permissions"), then asks a
**second** y/N before anything is downloaded and installed. After a successful install the command works
immediately (the plugin list, the `/` menu and the skills block of the system prompt reload) and your
original input is run. `n`, Esc or Enter at the first question dismisses the offer and remembers it in
`plugins.toml` (`[suggestions] dismissed = [...]`); each plugin is offered at most once per session.
Nothing is fetched before the first `y` and nothing is installed without the second. Offline or an
unreachable registry gives a one-line message. The built-in hints cover the plugins published in the default
registry: `docs-skills` (`/review`), `browser` (`/browse`) and `chrome` (`/chrome`). Their commands are in the `/`
menu before they are installed, marked "not installed: asks first", so they can be found; the desktop app offers
them the same way (a first yes, then the CLI's summary in a native dialog). In headless mode `pipishrimp run "/review x"` prints
`hint: /review is provided by the "docs-skills" plugin: pipishrimp plugin install docs-skills` on stderr and
sends the text unchanged. `/plugins` in the chat lists the installed plugins and their state.

State: `<config dir>/plugins.toml` (enabled flag, pinned version) and `plugins.lock` (name, version, sha256 of
the packaged files, source path). Directories honour `PIPISHRIMP_CONFIG_DIR` and `PIPI_SHRIMP_DATA_DIR`.
At every start the installed files are checked against `plugins.lock`; a plugin that was modified after
install is skipped with a warning (the chat shows it when it opens, as do `run` and `pipishrimp doctor`; the
same goes for command files that are skipped). Changes apply the next time `pipishrimp`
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

`[[mcp_servers]]` and `[[tool_providers]]` are described below.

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

**The quick way:** `pipishrimp mcp add <name> [options] -- <command> [args...]` wraps one MCP server in a plugin
and installs it (it asks nothing: you typed the command). Its tools appear as `<name>__mcp__<tool>`; manage it with
`pipishrimp plugin info|disable|remove <name>`; running `mcp add` again with the same name replaces it.

```sh
pipishrimp mcp add github --pass-env GITHUB_TOKEN -- npx -y @modelcontextprotocol/server-github
pipishrimp mcp add notes -e NOTES_DIR=/home/me/notes -- /opt/notes-mcp/bin/server --stdio
```

`-e KEY=VALUE` stores a value in the installed manifest; `--pass-env KEY` passes your own variable through when the
server starts (use it for tokens). The desktop app takes only `PATH` from your shell, so a token exported in a
shell profile does not reach a server it starts: store it with `pipishrimp plugin env <name> KEY=VALUE` instead. A
credential-like `permissions.env` variable with no value is reported when the server starts. `--timeout <secs>`
sets the per-call limit (default 60). A command given as a path
gets a small wrapper script inside the package. Everything below about servers (environment, permissions, logs,
failures) applies to it.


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
- `{workdir}` (the session's working directory), `{plugin_dir}` (the installed package) and `{data_dir}`
  (`<data dir>/plugins/<name>/data`, the plugin's own writable folder: created on first start, kept across
  updates, deleted with the plugin; pipishrimp 0.1.1+) are replaced in `args` and `env` values only. Other
  braces are left alone.
- **When it runs.** Installing and `plugin info` / `doctor` never start anything. The first model turn of a session
  starts the servers of enabled plugins (the model needs their tool list; the turn waits up to the server's
  `timeout_secs`, at most 120 s for its first start in the process, which may download it, and 30 s for a restart)
  and `--no-plugins` starts none. Servers
  stop when the CLI exits (graceful, then the whole process group is killed, so children never outlive it; on
  Windows the process tree, with `taskkill /T`, and servers run with a hidden console of their own).
  A plugin installed, enabled, updated or removed while the core keeps running (the desktop app) takes effect at the
  next turn: its servers start, or those of a removed or disabled plugin are stopped; unchanged servers keep running.
  A reinstall of the same version with other files replaces the running server.
- **Environment.** The server starts from an empty environment: only `PATH HOME LANG LC_ALL TERM TMPDIR`, the
  manifest's `env`, and the parent variables listed in `permissions.env` (or the value set for one with `plugin env`)
  are passed, plus `PYTHONDONTWRITEBYTECODE=1` (a `__pycache__` written into the package would count as a changed
  file; the manifest's `env` can override it). On Windows also the system and
  profile folders Node.js and the programs it starts need (`SYSTEMROOT`, `COMSPEC`, `PATHEXT`, `TEMP`, `TMP`,
  `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `PROGRAMDATA`, `PROGRAMFILES`, ...). API keys, tokens and other
  secrets (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*PASSWORD*`, `AWS_*`, `ANTHROPIC_*`, `OPENAI_*`, ...) reach it only if the
  plugin lists them in `permissions.env`, which `doctor` flags. The working directory is the session directory.
- **Tools.** Each tool appears to the model as `<plugin>__<server>__<tool>` (letters, digits, `_` and `-`, at most
  64 characters; a name that was shortened or collides gets an 8-character hash suffix). It can never replace a
  built-in tool. When the plugin also ships skills, its tools are offered once the session has loaded one of
  them (`/browse` asks for that), or called one of the tools before; a task that never needs the plugin does not
  carry its schemas (the browser's are 20 KB) in every request. Every call goes through the normal permission prompt; "allow for this session" on a low- or
  medium-risk tool covers all of its server's tools up to medium risk (high-risk ones are asked one by one). What the manifest claims is clamped: a tool
  that is not listed in `tools`, or not declared `read_only = true`, is not read-only; unlisted tools are high risk
  and any not-read-only tool is at least medium. Descriptions are cut to 1 KiB, schemas must be object schemas of at
  most 16 KiB (others are dropped), and results are capped at 64 KiB and shown to the model as untrusted data.
  A reply line over 32 MiB is discarded and the call answers with an error; the server keeps
  running.
  A longer result is cut after its last whole line before 64 KiB and kept whole (up to 4 MiB, the 8 newest per
  process, readable only by the session that got it): a note under it tells the model to read on, or search all
  of it, with the built-in `read_cut_output` tool (read-only, offered while any plugin tool is).
  Image blocks (PNG, JPEG, GIF, WebP; at most two per result, ~2.6 MB and 8000 px a side) are passed to models
  that read images and shown in the desktop app; other models get a note (see
  `docs/design/browser-automation.md` for how a model's image support is decided).
- **Failures.** A crashed server is restarted on the next call, at most 3 times within 5 minutes; after that it is
  `failed` until pipishrimp (or the desktop app) is restarted or the installed plugins change (a new chat or `/new`
  does not retry it): its tools answer with a clear error, and one notice is printed (stderr in
  `run`, the status line in the TUI). Per-call timeouts stop and restart the server. Cancelling a turn abandons the
  call without restarting it.
- **Logs.** The server's stderr goes to `<data dir>/plugins/<plugin>/logs/<server>.log` (1 MiB, 2 old files kept).
- **Look.** `pipishrimp plugin info <name>` shows each server, its state (not started / running / failed), the log
  path and timeout; `pipishrimp doctor` checks that each command resolves and each packaged file is present and
  executable. Neither starts a process.

Example (also the test fixture): `src-tauri/crates/pipishrimp-plugins/tests/fixtures/echo-mcp/`, a plugin whose
server is one python3 script speaking the MCP stdio protocol:

```
pipishrimp plugin install ./echo-mcp     # lists the server and says it starts a background process
pipishrimp plugin info echo-mcp
pipishrimp run "use the echo tool to say hi" --permission-mode allow-read-only
```

## Tool provider plugins

A plugin can ship a **program that pipishrimp starts and talks to** over that program's stdin/stdout. The program
offers tools to the model and, if the manifest allows it, can drive model sessions of its own (an "agent
extension"). The protocol is the core protocol (`docs/design/core-protocol.md`, sections 5, 9) in its restricted
**Plugin role**: nothing is exposed on a socket and no token exists; the pipe itself is the credential, and only
pipishrimp holds it. Plugins are **not sandboxed**: the program runs with your user permissions (the manifest
only limits what it can do through the protocol).

```toml
[[tool_providers]]
name    = "main"                          # ^[a-z0-9][a-z0-9-]{0,31}$ (labels the process, logs and `plugin info`)
command = "./bin/provider.py"             # package-relative file, or a bare name on PATH; may contain {platform}
args    = ["--workdir", "{workdir}"]      # same caps and placeholders as [[mcp_servers]]
env     = { ECHO_GREETING = "hi" }
timeout_secs        = 10                  # per tool call, 1..=300; absent = the core's default (120 s)
may_create_sessions = true                # may start model sessions on your behalf (default false)
max_permission_mode = "ask"               # ceiling for those sessions: deny | allow-read-only | ask | allow-all (default ask)
session_scoped      = false               # true: its tools are visible only in sessions it starts (needs may_create_sessions)
tools = [                                 # what you claim about each tool (see below)
  { name = "echo", read_only = true, risk = "low" },
  { name = "ask_model" },
]
```

- **Same rules as MCP servers.** Name, `args`, `env`, `timeout_secs` limits, the `{workdir}` / `{plugin_dir}` /
  `{data_dir}` placeholders, command resolution (a packaged file must exist, be executable and stay inside the package: no `..`,
  no absolute path, no symlinks; a bare name is looked up on `PATH`, never through a shell; on Windows `npx` finds
  `npx.cmd`, which runs through `cmd.exe`) and the scrubbed
  environment (`PATH HOME LANG LC_ALL TERM TMPDIR`, the manifest `env`, and `permissions.env`) are the ones of
  "MCP server plugins" above; the implementation is shared.
- **One provider per plugin.** The plugin's **name is the tool namespace**: the model sees `<plugin>__<tool>`. So a
  plugin with a provider needs a name of at most 32 characters (`^[a-z0-9][a-z0-9-]{0,31}$`) that is not one of
  `browser mcp core builtin system tool tools agent`, and a provider cannot share its `name` with an MCP server of
  the same plugin.
- **`{platform}`** in `command` is replaced by `<os>-<arch>` of the running binary (`macos-aarch64`, `macos-x86_64`,
  `linux-x86_64`, `linux-aarch64`, `windows-x86_64`), so one package can ship `bin/provider-macos-aarch64` and
  `bin/provider-linux-x86_64`. The command must then be a path inside the package; installing on a platform without a
  matching executable fails with `no usable build for this platform (<platform>)`.
- **What you consent to.** The install summary lists the provider (command and args, env keys, declared tools) under
  "each starts a background process on your machine" and, when `may_create_sessions` is set, the line `can start
  model sessions on your behalf (their tool calls still go through the permission gate; max permission mode: X)`.
- **When it runs.** Installing, `plugin info` and `doctor` never start anything. The first model turn of a run starts
  every enabled, checksum-verified provider and waits (at most `timeout_secs`, never more than 30 s) until it has
  finished its `initialize`. `--no-plugins`, a disabled, removed or tampered plugin start nothing; the checksum is
  verified again before every restart. Providers stop when the CLI exits (graceful, then the whole process group).
  Unlike MCP servers, a provider installed while the core runs is picked up only after a restart.
- **What the core enforces, from the manifest only** (nothing the program sends can widen it): it may create
  sessions only with `may_create_sessions`; the permission mode of its sessions is lowered to `max_permission_mode`
  (a request for `allow-all` becomes `ask`, so the call still prompts you; with `allow-read-only` a write is refused
  without a prompt); it sees and controls only sessions it created (any other session id answers `SCOPE_DENIED`
  with the same message as a non-existent one); it can **never** call `permission.respond`, `config.get`,
  `config.set` or `run.start`, nor pass a model provider override or acceptance commands. Limits per connection:
  8 sessions, 4 concurrent turns, 1 MiB request lines, 30 requests/s. `session_scoped = true` is forced by the core
  even if the program says nothing.
- **Tools and the permission gate.** The program declares its tools in `initialize`; the model sees
  `<plugin>__<tool>`. The program's own `readOnly` / `risk` claims are **replaced** by the manifest's `tools` table
  before the core sees them: a tool that is not listed is not read-only and high risk; listed `read_only = true`
  tools keep their `risk` (a read-only tool without one is medium); a tool that is not read-only is at least medium.
  Every call goes through the normal permission gate (`ask` prompts, `allow-read-only` runs only read-only tools).
- **Failures.** If the program exits (a crash in the middle of a call included) the call fails with a message naming
  the provider, its connection closes (its tools disappear, the turns of its sessions are cancelled) and it is
  started again with a short backoff and connected again (the tools return). After more than 3 restarts within 5
  minutes it stays `failed` (until pipishrimp is restarted or the installed plugins change) and one notice is printed (`plugin: tool provider '<plugin>/<name>' failed ...`; stderr
  in `run`, the status line in the TUI). A program that never completes `initialize` or is refused by the core is
  reported once, too. `timeout_secs` makes pipishrimp answer an overdue call itself with an error and send the
  program `capability.cancel`, without restarting it. Output lines of up to 4 MiB are accepted from the program.
- **Logs.** The program's stderr goes to `<data dir>/plugins/<plugin>/logs/<name>.log` (1 MiB, 2 old files).
- **From a registry.** A registry entry advertises the provider names and their rights:
  `provides.tool_providers = ["main"]` and `provides.provider_rights = {"main": {"may_create_sessions": true,
  "max_permission_mode": "ask"}}` (both filled in by `plugin pack` from the manifest; every advertised name needs a
  rights entry and the mode is `deny`, `allow-read-only`, `ask` or `allow-all`). Before the download the consent
  text lists each provider ("starts a background process on your machine"; the command and arguments are shown once
  the package is downloaded), the rights exactly as advertised, and says that provider plugins may start model
  sessions on your behalf. After the download the package's `plugin.toml` must match the entry (same names, same
  `may_create_sessions` and `max_permission_mode`), otherwise the install is refused ("package mismatch"). `plugin
  install <name>` then shows the full consent from the manifest (command line, env keys, declared tools) and asks;
  `--yes` skips the question only. The TUI offer's second question shows the pre-download text (names and rights are
  verified against the package before anything is installed, so they cannot differ). `plugin info <name>` of a
  registry plugin lists its providers and rights.
- **Updates.** `plugin update` treats a new or removed provider, a change of `may_create_sessions` or of
  `max_permission_mode` as a permissions change: it shows the diff (`+`/`~`/`-` tool provider lines) and asks, even
  when the permission lists are identical. `--yes` skips only that question; the signature guard stays stricter, as
  before. Non-interactive runs without `--yes` leave the old version in place.

### Writing a provider (the protocol)

Messages are JSON-RPC 2.0, one per line, on stdin (from pipishrimp) and stdout (to pipishrimp). **Write logs to
stderr only.** The reference implementation (also the test fixture) is
`src-tauri/crates/pipishrimp-plugins/tests/fixtures/echo-provider/`: `plugin.toml` plus `bin/provider.py` (python3,
standard library only); copy it as the template of your plugin. The handshake, exactly:

1. You send `initialize` first (a request, `id` of your choice) with the tools you offer. `plugin.name` must equal
   the plugin's name. `inputSchema` must be an object schema (at most 16 KiB); at most 64 tools; descriptions up to
   2 KiB. `readOnly` / `risk` may be sent but the manifest's `tools` table decides.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"plugin":{"name":"echo-provider","version":"1.0.0","tools":[{"name":"echo","description":"Echo the text back.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}},{"name":"slow","description":"Sleep for N seconds.","inputSchema":{"type":"object"}}]}}}
```

2. pipishrimp answers (`tools` lists the global tool names, yours included under their namespaced names):

```json
{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"coreVersion":"0.0.6","tools":["read_file","list_files","echo-provider__echo","echo-provider__slow"]}}
```

   A refused `initialize` (invalid tool name or schema, wrong `plugin.name`) answers with an error
   (`-32602`) and the connection stays uninitialized; a retry is allowed, otherwise exit.

3. From then on, each tool call arrives as a request. `capability` is your plugin name, `tool` is **your own** tool
   name (without the namespace), `requestId` equals the JSON-RPC `id`:

```json
{"jsonrpc":"2.0","id":"cap-1","method":"capability.invoke","params":{"capability":"echo-provider","tool":"echo","arguments":{"text":"hi"},"sessionId":"s1","turnId":"t1","requestId":"cap-1"}}
```

   You answer with the same `id`. `content` is the tool result text (cut at 64 KiB and shown to the model as
   untrusted data); `isError: true` makes it an error result. A JSON-RPC `error` answer also becomes an error result.
   Several calls can be in flight at once; answer them in any order (use threads or an event loop).

```json
{"jsonrpc":"2.0","id":"cap-1","result":{"content":"hello from the manifest: hi","isError":false}}
{"jsonrpc":"2.0","id":"cap-2","error":{"code":-32601,"message":"unknown tool"}}
```

4. When the turn is cancelled (or the manifest's `timeout_secs` passes) you receive a notification and should stop
   working; any later answer for that `id` is ignored:

```json
{"jsonrpc":"2.0","method":"capability.cancel","params":{"requestId":"cap-1","sessionId":"s1","turnId":"t1"}}
```

5. If the plugin has `may_create_sessions`, you can also send ordinary core requests (the connection is limited to
   the Plugin role described above) and you receive `event` notifications for your own sessions only:

```json
{"jsonrpc":"2.0","id":2,"method":"session.create","params":{"title":"my plugin"}}
{"jsonrpc":"2.0","id":2,"result":{"sessionId":"..."}}
{"jsonrpc":"2.0","id":3,"method":"turn.send","params":{"sessionId":"...","text":"summarise the repo","permissionMode":"allow-all"}}
{"jsonrpc":"2.0","method":"event","params":{"sessionId":"...","seq":3,"type":"text_delta","content":"..."}}
{"jsonrpc":"2.0","method":"event","params":{"sessionId":"...","seq":9,"type":"turn_complete","tokenUsage":null}}
```

   `permissionMode` above is lowered to the manifest's `max_permission_mode`; `permission_request` events of your
   sessions go to the user (you see them, but `permission.respond` is refused). The fixture's `ask_model` tool is
   this flow end to end: create a session, send a turn, wait for `turn_complete`, return the text.

6. When pipishrimp exits it closes your stdin: exit promptly (the whole process group is killed shortly after).

Try the template:

```
pipishrimp plugin install ./echo-provider    # lists the provider, says it starts a background process
pipishrimp plugin info echo-provider
pipishrimp run "use the echo tool to say hi"
```

`pipishrimp plugin info <name>` shows each provider, its state (not started / running / failed), the log path,
whether it can start sessions (and the ceiling), the namespace and the timeout; `pipishrimp doctor` checks that each
command resolves for this platform (packaged file present and executable, or found on `PATH`). Neither starts a
process. `plugin list` counts providers in the PROVIDES column.

## Publishing a plugin to a registry

A registry is a directory (or web location) with `index.json` and packages; the starter in
`packaging/plugin-registry/` shows the layout and `tools/build-plugin-index.sh` rebuilds it.

```
pipishrimp plugin pack ./my-plugin --out ./registry/packages --base-url packages --index ./registry/index.json
```

`pack` validates the plugin, writes `my-plugin-1.0.0.tar.gz` and merges this entry into the index:

```json
{ "name": "my-plugin", "description": "...", "license": "Apache-2.0",
  "versions": [ { "version": "1.0.0", "url": "packages/my-plugin-1.0.0.tar.gz",
      "sha256": "<64 hex>", "size": 1234,
      "compat": { "pipishrimp": ">=0.0.1", "protocol": 1 },
      "provides": { "skills": ["skills/docs-guide"], "commands": ["review"] },
      // MCP servers / providers add "mcp_servers": ["tools"], "tool_providers": ["main"] and
      // "provider_rights": {"main": {"may_create_sessions": true, "max_permission_mode": "ask"}} (plugin pack fills these)
      "permissions": { "fs_read": ["{workdir}"], "fs_write": [], "network": [], "exec": false, "env": [] } } ],
  "suggest": { "commands": ["review"], "keywords": [], "file_globs": [] } }
```

The whole index is `{"schema": 1, "updated": "YYYY-MM-DD", "plugins": [ ... ]}`. Rules clients enforce: names
`^[a-z0-9][a-z0-9-]{0,63}$`, semver versions (listed once), `sha256` 64 lowercase hex, `size` 1 byte to 10 MiB,
at most 500 plugins and 100 versions each; unknown fields are ignored. The package's own `plugin.toml` must say
exactly what the index advertised (name, version, compat, skills and commands, permissions); any difference
refuses the install, so review the permissions in the index diff. Never change a published version: bump it.
`suggest.commands` are slash commands that should trigger an install offer (hand-edited; rebuilds keep them).
See `packaging/plugin-registry/README.md` for the full workflow.

Package archives must be `.tar.gz`, at most 10 MiB, 200 files and 10 MiB expanded, with no symlinks, hardlinks,
device files, duplicate entries, absolute paths, `..` or backslashes; a single top-level directory is stripped;
file modes are normalised (setuid/setgid/sticky are dropped).

## Signatures

Registry packages can be signed with [minisign](https://jedisct1.github.io/minisign/). The CLI verifies a
signature offline (pure Rust, no `minisign` binary needed) over the exact bytes it downloaded, **after** the
sha256 check and **before** anything is unpacked or you are asked to consent. A signature answers one question:
"did a key I trust publish exactly these bytes". It is not a sandbox and says nothing about what the plugin does.

**As a user.** Trust a publisher's public key (the second line of their `minisign.pub`, or the file itself):

```sh
pipishrimp plugin trust add acme "RWQ...base64..." --comment "Acme plugins"   # or a path to minisign.pub
pipishrimp plugin trust list
pipishrimp plugin trust remove acme
```

```toml
# config.toml (written by the commands above; you can edit it by hand)
[plugins]
signatures = "if_present"          # off | if_present (default) | required
trusted_keys = [
  { id = "acme", public_key = "RWQ...", comment = "Acme plugins" },
]
```

`PIPISHRIMP_PLUGIN_SIGNATURES=off|if_present|required` overrides `signatures`. An invalid value or key is an
error, never a silent fallback. The project's own release key is not embedded yet (the built-in list is empty),
so nothing is trusted until you add a key.

| Policy | unsigned package | signed, no trusted keys configured | signed by a trusted key | signed by an unknown key / bad signature / malformed |
|---|---|---|---|---|
| `off` | installs (signatures are never fetched or parsed) | installs | installs, not checked | installs |
| `if_present` (default) | installs, consent says `signature: none (this package is not signed)` | installs, `signature: present but no trusted key is configured, not verified` | installs, `signature: verified (key <id>[, <trusted comment>])` | refused, nothing is unpacked |
| `required` | refused | refused | installs, verified | refused |

Where the signature comes from, in order: the entry's inline `signature`, its `signatureUrl`, else
`<package url>.minisig` (only when the policy is not `off`; a 404 means unsigned). Network failures, redirects to
non-https, or a signature over 4 KiB are errors, not "unsigned", so blocking a signature cannot downgrade you.
The `signature:` line is part of the consent summary of `install` and `update`; in the chat offer, the second
question shows what the registry entry lists (`signature: listed in the registry entry; verified against your
trusted keys when it is downloaded`) and the notice after the install reports the actual result. The lock
file records the id of the key that verified a version (`verified_by`); `pipishrimp doctor` reports the policy,
the number of trusted keys and installed registry plugins without a verified signature (a warning, a failure
under `required`). Local installs and `--link` are not signed and not checked.

**As a maintainer.** Keep the secret key offline; the CLI never handles it.

```sh
minisign -G -p minisign.pub -s minisign.key                    # once
pipishrimp plugin pack ./my-plugin --out registry/packages --base-url packages --index registry/index.json
minisign -S -s minisign.key -m registry/packages/my-plugin-1.0.0.tar.gz -t "my-plugin 1.0.0"
pipishrimp plugin pack ./my-plugin --out registry/packages --base-url packages --index registry/index.json \
    --signature registry/packages/my-plugin-1.0.0.tar.gz.minisig
```

Packing is deterministic, so the second `pack` writes the same bytes the signature was made over; `pack` checks that
the file is a well-formed signature and, if you have trusted the matching key, that it matches the archive (a stale
signature is refused). The entry gets the signature inline. Re-packing the same bytes without `--signature` keeps
it. Alternatively publish `my-plugin-1.0.0.tar.gz.minisig` next to the package (found by default) or point
`signatureUrl` at it. `tools/build-plugin-index.sh` embeds an existing `packages/<archive>.minisig`. Publish your
public key so users can `trust add` it. Rotating or revoking keys is not automated yet: users remove the old key and
add the new one, and a version signed by a key you no longer trust is refused under `if_present` and `required`.

## Trust

Plugin text is added to the model's instructions, so install only plugins you trust. The permissions block is
what the author says the plugin needs; it is shown, **not enforced**. Plugins are not sandboxed (a project decision):
an MCP server runs with your user permissions and can do anything you can, apart from the environment variables and
tool-call permission prompts described above. Install only plugins you would be willing to run as a program.

## Exit codes

`plugin ...`: 0 ok, 1 failed or declined (including an unreachable registry or a failed signature check), 2 usage error (including refusing
to install or to apply a permission- or signature-changing update without confirmation on a non-interactive stdin). `run`: 0 ok/accepted, 1 failed/rejected, 2 usage error.
