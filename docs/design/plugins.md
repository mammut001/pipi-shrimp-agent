# Plugins

Status: agreed design. Phases 1, 2, 3 and 4 are implemented (see "Phase 1 as built", "Phase 2 as built" and "Phase 3 as built" at the end); later phases are not.

## Why

The core should stay small and fast (the CLI is a ~16 MB single binary that starts in milliseconds
and idles at ~16 MB of RAM). Everything optional (orchestrator, browser, document skills, extra
tools, MCP servers, prompt packs) should be installable **on demand**, and the CLI should be able to
**suggest** a plugin at the moment it would help ("this needs the `orchestrator` plugin, install?").

A plugin is something the user installs deliberately. It is never auto-installed and never changes
what the core is allowed to do without the user's consent.

## What stays in the core, what becomes a plugin

| Core (always there) | Plugin candidates |
|---|---|
| session loop, providers, onboarding, keychain | orchestrator (spawn_agent, workers, agents panel data) |
| built-in tools: read/write/edit/search/exec | browser tools (already a "client capability" today) |
| permission gate, path/command safety checks | document skills (docx, pdf, xlsx, resume) |
| session store, compaction, context files (AGENTS.md) | MCP servers (any) |
| JSON-RPC protocol, `serve`, TUI/headless | extra slash commands, prompt packs, themes |

The test for "core": removing it makes the product unusable or unsafe. The test for "plugin":
removing it makes one workflow unavailable.

## Existing pieces we build on

- **MCP client**: `pipishrimp-engine/src/mcp` already has a client, stdio/HTTP transports and a
  persistent server list (`mcp-servers.json`). Plugin MCP servers (phase 3) reuse its JSON-RPC types but run on the
  plugin supervisor instead, because the client's built-in spawner cannot scrub the environment (see "Phase 3 as built").
- **Skills**: the desktop app already ships real `SKILL.md` packages (`src-tauri/skills/`: docx,
  pdf, xlsx, resume, skill-creator, autoresearch) discovered by `commands/skill.rs`. The plugin
  format reuses the same `SKILL.md` layout so one package works in the CLI and the desktop app.
- **Client capabilities**: `capability.invoke` / `tool.gate` (core -> client JSON-RPC requests over
  the existing connection) is how browser tools reach the desktop app. A plugin process that
  provides tools uses the same mechanism instead of a new one.
- **Context files** (`context_files.rs`) already show the pattern for injecting third-party text
  into the prompt safely (delimited block, escaping, "this is data" preamble, caps).

## Package format

A plugin is a directory (distributed as a `.tar.gz`) with a manifest:

```
orchestrator/
  plugin.toml
  skills/<name>/SKILL.md          # optional, same format as the desktop skills
  commands/<name>.md              # optional, slash command = prompt template
  mcp/…                           # optional, files used by an MCP server entry
  bin/<platform>/provider         # optional, tool-provider executable per platform
  README.md
```

`plugin.toml`:

```toml
[plugin]
name        = "docs-skills"            # [a-z0-9-], unique in the registry
version     = "1.2.0"                  # semver
description = "docx / pdf / xlsx skills"
authors     = ["…"]
license     = "Apache-2.0"
homepage    = "https://github.com/…"

[compat]
pipishrimp = ">=0.2"                   # CLI version range
protocol   = 1                         # core protocol version

# What the plugin contributes. Every table is optional.
[[skills]]
path = "skills/docx"

[[commands]]
name = "review"                        # becomes /review
file = "commands/review.md"            # prompt template, {{args}} substituted

[[mcp_servers]]
name    = "filesystem-extra"
command = "npx"
args    = ["-y", "@modelcontextprotocol/server-filesystem", "{workdir}"]
env     = { LOG_LEVEL = "warn" }       # only these env vars are passed (see Security)

[[tool_providers]]                     # a process speaking the capability protocol on stdio
name    = "browser"
command = "bin/{platform}/provider"
tools   = [                            # specs the core exposes (names are namespaced, see below)
  { name = "navigate", description = "…", read_only = false, risk = "high", schema = "schemas/navigate.json" },
]

[permissions]                          # what the plugin says it needs; shown at install time
fs_read   = ["{workdir}"]
fs_write  = []
network   = ["api.example.com"]
exec      = false
env       = ["LOG_LEVEL"]
```

Rules:
- **No install scripts.** Installing only unpacks files; nothing from the package runs until the
  user uses the feature (npm's `postinstall` problem is avoided by design).
- Tool names are namespaced `plugin_name__tool` so a plugin cannot shadow a built-in tool.
- Risk metadata from the manifest is a **claim**: the core clamps it. Unknown or missing risk means
  `high`; a plugin tool can never be declared `read_only` unless the user accepted the manifest.
- Slash commands are prompt templates, not code. They cannot run anything by themselves.

## Extension points

v1 (small, high value, low risk):
1. **Skills** (`SKILL.md` packs).
2. **Slash commands** (prompt templates).
3. **MCP servers** (managed processes, tools exposed through the existing MCP client).

v2 (shipped in phase 4):
4. **Tool providers**: a plugin process that connects over stdio and answers `capability.invoke`,
   with a manifest-declared tool list. Browser becoming the first official one is still open (see
   "Phase 4 as built").

v3 (shipped in phase 4 together with v2, as one connection):
5. **Session-control plugins**: a plugin child process that drives sessions through the normal
   protocol. The core host spawns the child and serves the protocol over **that child's stdio**
   (no tokens, no sockets, nothing to leak: only the host holds the pipe) in a restricted
   `ConnectionRole::Plugin(PluginScope)` (see core-protocol.md section 9). The plugin may
   `session.create`/`resume`/`list`, `turn.send`/`cancel`, `agent.list`/`cancel` and read events
   strictly for sessions it created; it cannot call `config.*`, `permission.respond` (permission
   requests of its sessions go to the primary client's gate like any session), `run.start`, or any
   provider/keychain method. It declares the tools it offers in `initialize`
   (`<plugin>__<tool>`, global or visible only in its own sessions). The orchestrator can then
   live outside the core: it exposes `spawn_agent` etc. as a tool provider and runs workers as
   ordinary sessions. Limits (sessions, concurrent turns, request rate and size, permission-mode
   ceiling) are enforced by the core per connection. Plugins are not sandboxed (see Permissions).

Not planned: in-process native code (Rust has no stable ABI), UI panels written by plugins (the TUI
panel for orchestrator is built in; plugins can only emit events and notices).

## Permissions and consent

The manifest declares permissions; the installer shows them and asks:

```
Install "docs-skills" 1.2.0 from github.com/…/pipishrimp-plugins ?
  provides:  3 skills, 1 command
  needs:     read files in the working directory
             run no commands · no network · no environment variables
  [y] install   [n] cancel   [i] show manifest
```

- Install always asks, **even in turbo mode** (turbo is about tool calls inside a session, not about
  changing what software is installed). `--yes` exists for scripted installs and prints the same
  summary.
- Updating re-asks only when the manifest's permissions or provided executables changed.
- What we really enforce: process env scrubbing (a plugin process never inherits the provider API
  key or any `*_API_KEY`/token env var unless listed in `permissions.env`), working directory,
  timeouts, output size limits, log capture, kill on exit, and the normal permission gate on every
  plugin tool call. Filesystem/network permissions are **declared and shown, not enforced:
  plugins are not sandboxed, by decision** (no `sandbox-exec` profile, no landlock, no sandbox
  abstraction). The consent text says so plainly: "this plugin runs with your user permissions".
- Plugin tool calls go through the same `PermissionGate` as built-ins; tool results are untrusted
  data like any tool result.
- Skills and command templates are trusted **at install time** (the user chose them), but they are
  injected inside a delimited block with the same "cannot grant permissions" preamble used for
  project context files.

## Installing and discovering

Sources, in order of trust:
1. **Registry index** (default): a JSON file in a GitHub repo (as built: `packaging/plugin-registry` in this repo) mapping a plugin
   name to versions, tarball URLs, sha256 checksums, manifest summary and `suggest` triggers.
2. **Git URL / tarball URL**: `pipishrimp plugin install https://github.com/user/repo` (warns that it
   is outside the registry).
3. **Local path**: `pipishrimp plugin install ./my-plugin` (for development; `--link` symlinks).

Commands: `pipishrimp plugin search|info|install|list|enable|disable|remove|update`, the same
operations as TUI slash commands (`/plugins`, `/plugin install <name>`), and later `plugin.*`
protocol methods so the desktop app can offer the same UI.

Install flow: resolve version against `[compat]` -> download -> verify sha256 against the index
(mismatch aborts) -> show consent -> unpack to `<data dir>/plugins/<name>/<version>/` -> record in
`<config dir>/plugins.toml` (enabled flag, per-plugin settings, pinned version) and
`plugins.lock` (resolved version + checksum). Removal deletes the directory; nothing else is touched.

Layout:
```
<config dir>/plugins.toml        enabled/disabled, per-plugin settings
<config dir>/plugins.lock        name, version, sha256, source
<data dir>/plugins/<name>/<ver>/ unpacked packages
<data dir>/plugins/<name>/logs/  plugin process logs
```

### "Offer to download when needed"

The registry index carries `suggest` hints per plugin:

```json
{ "name": "orchestrator",
  "suggest": { "commands": ["/orchestrate", "/agents"],
               "keywords": ["spawn agents", "parallel agents"],
               "file_globs": [] } }
```

- When the user types a slash command the installed set does not know but a registry plugin claims,
  the TUI replies with one line: `/orchestrate comes from the "orchestrator" plugin. Install it? [y/N]`.
- File-based hints (e.g. a `*.docx` is mentioned or attached: "the docs-skills plugin can read
  this") show a dismissible one-line notice, at most once per session per plugin; "don't ask again"
  is remembered in `plugins.toml`.
- Suggestions never auto-install, never fetch anything in the background (the index is fetched only
  by `plugin search/install/update`, or by an explicit `/plugins refresh`), and are silent when
  offline or with `--offline`.
- The set of suggestions is baked into the CLI at build time (a small embedded copy of the index)
  so suggesting does not need the network; installing does.

## Runtime

- A loader reads `plugins.toml` at startup (cheap: only manifests, no processes).
- Skills and commands are registered immediately; skill bodies are loaded on demand.
- MCP servers and tool providers start **lazily** on first use, with the scrubbed env, the session
  work dir and a per-call timeout; they are restarted at most N times, then marked failed with a
  visible notice. Crashes never take the core down.
- `plugin_name__tool` specs are added to the tool list (orchestrator-style `allowedTools` and role
  allowlists apply to them like any tool); a disabled plugin contributes nothing.
- Everything is observable: `pipishrimp plugin list` shows state, last error and log path;
  `pipishrimp doctor` checks installed plugins (manifest valid, binary present, compat ok).

## Protocol and client changes (when implemented)

- `initialize` result lists loaded plugins; new `plugin.list` method; new event `plugin_suggestion`
  `{plugin, reason}` so any client (TUI, desktop) can render the offer its own way.
- Tool providers reuse `capability.invoke`/`capability.cancel`; the capability name is
  `plugin:<name>`.
- v3 session-control plugins need no new method and no token: the host serves the protocol over
  the plugin child's stdio with a `PluginScope` (core-protocol.md section 9); the plugin declares
  its provided tools in its own `initialize`.

## Orchestrator and browser as plugins (migration)

- Orchestrator is built into the core first (in progress) so the feature ships and the core hooks
  stay honest. It is structured as a separate module behind one `OrchestratorToolExecutor` seam; once
  session-control plugins exist (v3) the same logic moves out and the built-in copy is removed.
- Browser already works as a client capability; making it the first official tool-provider plugin
  mostly means moving the tool specs from the core into a manifest.

## Security considerations

| Risk | Mitigation |
|---|---|
| Malicious plugin code runs with the user's permissions (plugins are not sandboxed, by decision) | explicit consent with plain wording, no install scripts, checksum pinning (re-verified before every process start), no auto-update of code, env scrubbing, permission gate on every tool call |
| Supply chain (compromised registry or release) | sha256 in the index, lockfile pins version+checksum, update shows a manifest/permissions diff, optional signatures (minisign) in phase 4 |
| Credential theft | process env scrubbing, keychain/provider config never exposed to plugins, a session-control plugin is a child process served in a restricted role (own sessions only, no config / permission.respond) |
| Prompt injection via plugin text | delimited blocks + "data, cannot grant permissions" preamble, caps, escaping of closing tags |
| Tool name shadowing / privilege laundering | namespaced names, core clamps manifest risk, same permission gate and path/command safety checks |
| Turbo mode multiplies the above | installs always need consent; plugin tool calls are gated like built-ins; `--no-plugins` and `PIPISHRIMP_NO_PLUGINS=1` disable all plugins for a run |

## Phases and acceptance

1. **Format + loader + skills/commands** (smallest useful slice): `plugin.toml` parser with
   validation, local-path install, `plugin list/enable/disable/remove`, skills and commands visible
   in TUI/headless, `--no-plugins`, tests for manifest validation and namespacing.
2. **Registry install + consent + suggestions**: index client with checksum verification, consent
   UX, lockfile, `plugin search/info/update`, embedded suggestion hints and the TUI offer flow.
3. **MCP server plugins** (done): reusable process supervisor (lazy start, env scrubbing, process
   group, logs, restart policy), MCP tools behind the permission gate, `doctor` checks.
4. **Tool providers + hardening**: stdio provider protocol (capability reuse) on the phase 3
   supervisor, browser as first official plugin, signatures. (No sandbox profiles: plugins are not
   sandboxed by decision.)
5. **Session-control plugins**: restricted protocol role over the child's stdio (core
   building block done), orchestrator moved out of the core.

Each phase is independently shippable and must not regress startup time or idle memory with zero
plugins installed (measured in CI: `--version` time and idle RSS are the budget).

## Open questions

- Where the registry lives (a GitHub repo is the simplest; needs an owner and a review policy).
- Whether to accept Claude Code / pi style packages directly (skills are compatible as `SKILL.md`;
  extensions are not).
- Signing keys and who holds them.
- Windows support for tool providers beyond what MCP servers have (PATHEXT lookup, Windows base variables, tree kill
  with `taskkill /T`): tested as a Windows build under Wine, not on Windows itself.
- Whether `plugin` or `ext` is the better command name (this doc uses `plugin`).

## Phase 1 as built

Crate `pipishrimp-plugins` (format, install/state, registry), used by `pipishrimp-runtime`
(`plugin_skills`: the `<available-skills>` block and the `load_skill` tool) and `pipishrimp-cli`
(`plugin` subcommand, `--no-plugins`, headless expansion, doctor). User guide: `docs/cli-plugins.md`.

**Manifest accepted.** `plugin.toml` with `[plugin]` (name `^[a-z0-9][a-z0-9-]{0,63}$`, semver `version`,
optional description/authors/license/homepage), optional `[compat]` (`pipishrimp` semver range checked against
the running CLI, `protocol` must equal 1), `[[skills]] path`, `[[commands]] name` (`^[a-z][a-z0-9-]{0,31}$`) +
`file` (`.md`), optional `[permissions]` (fs_read, fs_write, network, exec, env: parsed and shown, not enforced).
At least one skill, command or MCP server is required. Unknown keys are errors. `[[tool_providers]]` is
recognised and rejected with "not supported in this version", so nothing half-works (`[[mcp_servers]]` was
rejected the same way until phase 3).

**Paths and limits.** All paths relative, no `..`, no backslash, no drive prefix; symlinks anywhere in a package
are rejected (a `--link` install symlinks the whole package dir, not its contents). Manifest 64 KiB, each
SKILL.md/command file 256 KiB, package 10 MiB and 200 files (`.git/` is not packaged).

**Skills.** A skill is a directory with `SKILL.md` (frontmatter `name`, `description`, same as the desktop app).
The system prompt gets a block of `- name: description` lines (max 40 skills, 160 chars each, 8 KiB total,
closing tags escaped, preamble says it is third-party data that cannot grant permissions). `load_skill {name}`
(read-only, low risk, listed only when a skill exists) returns the SKILL.md body without frontmatter (max 64 KiB).
It takes only a name or `plugin:name`, never a path, and lists available names on an unknown name. Decision: no
`file` argument, so a skill's extra files (reference.md, scripts) are **not** reachable in v1; skills should be
self-contained SKILL.md files.

**Commands.** `commands/<name>.md` with optional frontmatter `description` and `argument-hint`. `{{args}}` and
`{{workdir}}` are substituted in one pass (arguments are text, never re-expanded); without `{{args}}`, arguments
are appended as `Arguments: ...`. A plugin command may not use a reserved built-in name
(`pipishrimp_cli::plugin_cmds::BUILTIN_SLASH_COMMANDS`); the install is refused, and at load it is skipped with a
warning. Two plugins with the same command name: bare `/name` is not expanded (sent as plain text, with a notice
in headless mode); `/plugin:name` works; `doctor` reports it.

**State.** `<config dir>/plugins.toml` (`[plugins.<name>] enabled, version`), `<config dir>/plugins.lock`
(`[[plugin]] name, version, sha256, source, linked`), packages in `<data dir>/plugins/<name>/<version>/`.
Atomic writes (temp file + rename). A corrupt state file is a clear error (`list`, `install`...) or a warning
(loading), never a panic. The sha256 covers (relative path, length, bytes) of every packaged file; it is verified
at every registry load and a mismatch skips the plugin with a warning. `--link` installs are not checksum-enforced
(you are editing them).

**Install.** Always prints the consent summary and asks `[y/N]` (also in turbo mode); `--yes` skips only the
question; non-interactive stdin without `--yes` refuses. Same version needs `--force`. No install scripts.

**Switches.** `--no-plugins` (global flag, sets `PIPISHRIMP_NO_PLUGINS=1` so a child core inherits it) and the env
var itself disable skills, commands and `load_skill`. Plugin changes take effect at the next start; `load_skill`
re-reads state on each call.

**Exit codes** (`pipishrimp plugin ...`): 0 ok, 1 failed or declined, 2 usage error, including refusing to install
on a non-interactive stdin without `--yes` and an invalid plugin name for `remove`. Headless `run` keeps its own
codes (0/1/2).

**API for clients (TUI):** `pipishrimp_plugins::PluginRegistry::load(LoadOptions)`, `.commands()`, `.skills()`,
`.expand_command(input) -> Option<ExpandedCommand {prompt, notice, ..}>`, `.summary()`, `.warnings()`; the CLI's
`ContextLoader::plugins()` holds the registry and `ContextLoader::system_prompt()` already appends the skills block.

Phase 1 did not include registry/network install, `update` or suggestions (now phase 2, below); MCP and tool-provider plugins are phases 3-5.

## Phase 2 as built

Registry install, consent, updates and suggestions. Code: `pipishrimp-plugins` (`index`, `fetch`, `client`,
`extract`, `pack`, `registry_install`, `suggest`) and `pipishrimp-cli` (`plugin_net`, `plugin_cmds`, `tui/offer`).
User guide and publishing: `docs/cli-plugins.md`; starter registry: `packaging/plugin-registry/`.

**Index format** (JSON, `schema: 1`, at most 1 MiB):
`{schema, updated?, plugins: [{name, description?, homepage?, license?, versions: [{version, url, sha256, size,
compat: {pipishrimp?, protocol?}, provides: {skills: [paths], commands: [names]}, permissions: {fs_read, fs_write,
network, exec, env}}], suggest: {commands, keywords, file_globs}}]}`. Required: `schema` (must be 1), `plugins`,
per plugin `name` and non-empty `versions`, per version `version` (semver), `url`, `sha256` (64 lowercase hex),
`size` (1 byte to 10 MiB) and a non-empty `provides`; optional `signature` / `signatureUrl` (see "Signatures (as built)"). Unknown fields are ignored (forward compatibility), except
inside `permissions`, where an unknown permission kind is an error so that nothing the user should be told about is
silently dropped. Caps: 500 plugins, 100 versions per plugin, 500 chars of description, 2048 of url, 50 entries of
200 chars per permission list, 20 entries of 100 chars per suggest list. Duplicate plugin names and duplicate
versions are errors. Decisions: `updated` is optional; `provides` lists skill directories and command names (not just
counts) so consent can name them; `compat` fields are optional (absent = any), as in the manifest. `url` may be an
absolute https URL or relative to the index location; a `file://` package URL is accepted only when the index itself
is local (a remote index can never make the CLI read local files).

**Registry location.** env `PIPISHRIMP_PLUGIN_INDEX` > `config.toml` `[plugins] registry` (additive; older files load,
the table survives onboarding persist and logout like `[orchestrator]`) > the default constant
`https://raw.githubusercontent.com/mammut001/pipi-shrimp-agent/main/packaging/plugin-registry/index.json` (the registry
in this repository, published by merging to `main`; a failure names the registry and how to use another one). Values:
https URL, file path or `file://` URL.

**Client and cache.** Fetching happens only inside `plugin search|install|update|refresh` and after an accepted offer;
never at startup, never in the background. Cache: `<data dir>/plugins/.cache/index.json` (`{source, fetched_at, body}`),
TTL 24 h, keyed by source (another registry's cache is ignored); a fresh cache is used without a request; an expired
one triggers a fetch, and if that fails the stale copy is used with a notice (`using the cached registry index from 3d
ago (registry unreachable: ...)`). `--offline` / `PIPISHRIMP_OFFLINE=1`: cache only (stale with a notice, none = a clear
error), and package downloads are refused unless the registry is local. Local registries are read directly and not
cached (also offline). Transport: https required (plain http only with `PIPISHRIMP_ALLOW_INSECURE_PLUGIN_SOURCES=1`),
redirects at most 5 and https only, index 1 MiB and package 10 MiB caps enforced while streaming (a package is also
capped at the `size` the index advertised), connect timeout 10 s, total 20 s (index) / 60 s (package),
`User-Agent: pipishrimp/<version>`, no cookies or auth headers. reqwest with rustls (the CLI already used it); new
dependencies are `tar` and `flate2` (pure-Rust backend) plus `serde_json`/`semver`/`tokio` features; the CLI tree still
has none of the desktop stacks.

**Download and extraction.** The archive is read into memory (at most 10 MiB), its size and sha256 are checked against
the index (mismatch: nothing is written anywhere), then extracted into a fresh directory under `<data dir>/plugins/.tmp/`
(removed afterwards). Refused: absolute paths, `..`, backslashes, drive prefixes, NUL, non-UTF-8 names, symlinks, hardlinks,
devices and fifos, duplicate entries (also differing only in case), a path that is both file and directory, more than 200
files, more than 10 MiB expanded (the decompressed stream is itself capped, so a gzip bomb stops early). Modes are
normalised to 0644, or 0755 when the owner-execute bit was set; setuid/setgid/sticky never survive. A single top-level
directory is stripped. Then the phase-1 pipeline runs unchanged (manifest validation, compat, reserved names, file scan,
checksum, consent, state, lock) and the package's `plugin.toml` must equal the index entry in name, version, compat,
provides and permissions (order-insensitive); any difference refuses the install and prints both permission sets. The lock
entry gets `source = "registry:<index location>"` and `archive_sha256`.

**Versions.** `select` takes the highest semver version whose `compat` matches this CLI and protocol 1; pre-release
versions are never picked automatically and need `name@1.2.0-rc.1`. When nothing matches, the error names the newest
version and why it does not fit. A pre-release CLI (`0.3.0-rc.1`) satisfies a range written for `0.3`.

**Commands.** `plugin search [term]`, `info <name>` (installed: from disk, plus registry versions when it came from the
registry; not installed: the registry entry), `install <name>[@version] [--yes] [--force]` (an existing directory with that
name stays a phase-1 local install and a note says so; installing a plugin that is already installed is refused and points
to `update`, or `--force`), `update [name] [--check] [--yes]`, `refresh`, `pack <dir> [--out] [--base-url] [--index]`.
Exit codes as in phase 1 (0 ok, 1 failed/declined/unreachable, 2 usage or refusing to ask without a terminal). Consent for a
registry install is asked after download and verification, from the package's own manifest (same text as a local install,
with `source: registry:... (downloaded, sha256 verified)`), also in turbo mode.

**Update semantics.** Candidates are plugins whose lock source is `registry:<the configured registry>` (local-path, linked
and other-registry installs are skipped with the reason). The new package is downloaded, verified and extracted first;
then its permissions are compared with the installed manifest. Identical: a one-line notice
(`updating alpha 1.0.0 -> 1.1.0 (permissions unchanged)`), no question, also without a terminal. Changed: a `+`/`-`
permission diff plus the full summary, then a question (`--yes` skips only the question; no terminal and no `--yes` =
refuse, exit 2; applies in turbo mode too). Activation keeps the old version directory, writes the new one, lock and state
(the existing pipeline), re-checks the plugin with the same inspection every start performs, and only then deletes the old
version and its lock entry. Any failure restores the previous `plugins.toml` and `plugins.lock` byte for byte and removes the
new directory. A disabled plugin stays disabled. Deviation from the original text of this doc: "update re-asks only when
permissions or provided executables changed" - there are no executables yet, so only permissions matter; changed
skills/commands are mentioned in the notice but need no question.

**Packing.** `plugin pack` validates like an install (manifest, files, reserved command names), writes
`<name>-<version>.tar.gz` deterministically (entries sorted by path, mtime 0, uid/gid 0, no names, modes 0644/0755, gzip header
without name or time) and prints sha256, size and the index entry; `--base-url` prefixes the entry's `url`; `--index` merges the
entry into an `index.json` (versions added or replaced, an existing plugin's `suggest` kept, plugins and versions sorted,
`updated` set to today, written atomically, an invalid existing index is never overwritten).

**Suggestions.** `crates/pipishrimp-plugins/data/suggestions.json` (embedded with `include_str!`) holds hints for the
plugins of the default registry: `docs-skills` (`review`), `browser` (`browse`) and `chrome` (`chrome`); a test checks that
each one is in `packaging/plugin-registry/index.json` and provides its commands (an offer for a plugin the registry lacks
ends in a failed install). Suggesting needs no network. Only `commands` are used in this version (`keywords` and
`file_globs` are carried but unused): they are listed in the `/` menu (TUI) and in `plugin commands` (`installed: false`,
desktop) before the plugin is installed, and typing one starts the offer. A dismissed plugin's commands leave the menu.
Offer flow in the TUI (`tui/offer.rs`, a pure state machine tested with a fake installer):
unknown `/cmd` matching an uninstalled plugin that is not in `plugins.toml` `[suggestions] dismissed` and was not offered this
session -> one-line offer `[y/N]` -> `y`: background fetch of that index entry with a visible "fetching" notice -> consent
summary (version, source, provides, permissions, "runs with your user permissions") and a second y/N -> `y`: background
download + install -> plugin registry reloaded (`ContextLoader::reload_plugins`), catalog extended, skills block present in
the next turn's system prompt, and the original input runs as the now-known command. `n`/Esc/Enter at the first question
writes the dismissal; at the second it only cancels (decision: not remembered). Never auto-installs; nothing is fetched before
the first `y`; one offer at a time; all failures (offline, unreachable, bad index, install error) become one notice line.
Headless `run "/review x"` prints a one-line stderr hint (not with `--quiet`, `--no-plugins` or when installed) and sends the
text unchanged. `/plugins` lists installed plugins with state.

**Not done yet.** Signatures were added afterwards (see "Signatures (as built)"; without a trusted key the index and packages are still
checked by sha256 only, and the index itself is unauthenticated: whoever controls it controls what is offered); sandboxing of the declared permissions; MCP-server and
tool-provider plugin kinds (phases 3-5); keyword and file-glob suggestions; `/plugins search` and in-chat update/remove;
`plugin.*` protocol methods and the desktop UI; installs from a repository or tarball URL outside a registry. (The registry itself now lives in this repository,
`packaging/plugin-registry`, read from `main`.)

Not built yet: registry/network install, `update`, suggestions, MCP and tool-provider plugins (phases 2-5).

## Signatures (as built)

Detached [minisign](https://jedisct1.github.io/minisign/) signatures over the package archive, verified offline with
the pure-Rust `minisign-verify` crate. Code: `pipishrimp_plugins::signature` (policy, trust store, verification),
`fetch::fetch_signature`, `registry_install` (wiring), `pipishrimp-cli` `plugin_trust` (config and `plugin trust`).
No sandboxing is involved (decision): a signature only answers "did a key I trust publish exactly these bytes".
User guide: `docs/cli-plugins.md` ("Signatures").

**Index fields** (per version entry, both optional, additive; ignored by older clients; `index.rs`):

```json
{ "url": "mytool-1.2.0.tar.gz", "sha256": "...",
  "signature": "untrusted comment: ...\nRUQ...\ntrusted comment: ...\n...",
  "signatureUrl": "https://.../mytool-1.2.0.tar.gz.minisig" }
```

`signature` is the inline `.minisig` text, at most 4 KiB; `signatureUrl` is an absolute https URL or relative to the
index with the same rules as `url` (a remote index can never point it at `file://`). Index validation checks size,
non-empty and no control characters other than newlines, and `signatureUrl` like any URL; it does **not** decode the
signature, so one broken entry cannot lock `off` users out of the whole registry. Decoding happens when the policy
looks at it (and in `plugin pack --signature`). A version without either field falls back to `<url>.minisig`.

**Config** (additive; `[plugins]` survives onboarding persist, logout and `config set provider`, which previously
dropped it): `signatures = "off" | "if_present" | "required"` (default `DEFAULT_POLICY` = `if_present`) and
`trusted_keys = [{ id, public_key, comment }]`. Env `PIPISHRIMP_PLUGIN_SIGNATURES` overrides the policy. `Net` builds one
`SignatureConfig { policy, store }` per process: `TrustStore::with_extra(parse_trusted_keys(..))`, where the embedded
list (`data/trusted-keys.json`) is **empty** today with a documented placeholder for the future project key. An
unreadable config file, an invalid policy or an invalid key is an error (never a silent fallback to a weaker policy).
`plugin trust add|list|remove` edit `trusted_keys` (keys are validated with `parse_trusted_keys`; an id equal to a built-in
key is refused; a different key under an existing id must be removed first; output never contains key text, only ids,
comments and `key_fingerprint`: first 16 hex digits of the sha256 of the base64 key text).

**Install and update flow** (`registry_install::prepare`, shared by `install`, `update` and the TUI offer):

1. download into memory, check size and sha256 against the index (a mismatch writes nothing);
2. `fetch_signature(policy)`: `off` returns nothing without looking; else inline `signature`, else `signatureUrl`, else
   `<url>.minisig`; a 404 (or a missing local file) is "unsigned"; any other failure (network, https-only redirect rule,
   5 redirects, 20 s timeout, 4 KiB cap, offline for a remote location, bad UTF-8) is an error so that blocking or
   stripping a signature cannot pass for "unsigned";
3. `SignatureConfig::evaluate` on the downloaded bytes (never re-packed ones; in memory, no temp file) -> `SignatureReport`;
4. only then extract, cross-check the manifest, show consent, install. The consent summary has the line
   `signature: verified (key <id>[, <trusted comment>])`, `signature: none (this package is not signed)`,
   `signature: present but no trusted key is configured, not verified`, or `signature: not checked (signature checking is
   off)`. Comments are stripped of control characters and cut at 120 chars. The lock entry records `verified_by = "<key id>"`
   (additive, optional).

Policy matrix (`SignaturePolicy::evaluate`): `off`: never fetched or parsed, always installs. `if_present`: no signature ->
installs with the `none` line; signature and empty trust store -> installs with the `not verified` line; signature and a
non-empty store -> must verify (unknown key = "signed by a key you do not trust", wrong bytes = "does not match the
package", unparsable = "malformed"; all hard errors, nothing unpacked). `required`: no signature, empty store, unknown
key, bad or malformed signature are all hard errors. Errors are reported as `<name> <version>: signature check failed: ...;
nothing was installed` (exit 1).

**Update guard.** `apply_update` compares the lock's `verified_by` of the installed version with the new package's
report. Same key: proceed as before (the notice gains the signature line). The installed version was verified but the new
one is unsigned, skipped, or verified by a different key: a `WARNING` with the reason and the signature line, then an
interactive question; **`--yes` does not skip it** and without a terminal the outcome is `SignatureRefused` (exit 2), so
the permissions-unchanged fast path can never silently drop a signature. An invalid signature on an update is an error,
not a question. With policy `off` nothing is evaluated, so the guard is off too (the new lock entry has no `verified_by`).
Rollback restores state and lock byte for byte as before.

**TUI offer.** The second consent text is built before the download (nothing is fetched before the second `y`), so it carries
what the entry lists: `signature: listed in the registry entry; verified against your trusted keys when it is downloaded`,
`... listed ..., but no trusted key is configured to verify it`, `none listed ... (a .minisig next to the package is looked up
when it is downloaded)` (with `required`: "the install is refused unless one is found"), or `not checked (... off)`. The real
verification still happens after the second `y` and before extraction; the closing notice reports the result
(`installed x 1.0.0 (signature: verified (key team, ...))`). Deviation from the first plan, which wanted the verified line
itself before the question: that would need a download before consent.

**Commands.** `plugin info` shows the installed version's signature status (from the lock) and, per registry version,
whether the entry lists a signature, plus the active policy. `plugin pack --signature <file.minisig>` embeds an existing
signature inline after checking it is well-formed and, when a trusted key matches, that it verifies against the just-packed
archive (a signature of other bytes is refused); without it `pack` prints the `minisign -S -m <archive>` hint. The CLI never
reads or creates secret keys. Re-packing the same bytes without `--signature` keeps the index entry's existing signature.
`tools/build-plugin-index.sh` passes `--signature packages/<archive>.minisig` when that file exists (first run writes the
archive, the maintainer signs it, a second run embeds the signature; a published version still may not change bytes).
`pipishrimp doctor` prints `plugin signatures: policy ..., N trusted key(s)` and lists installed registry plugins without a
verified signature (a warning; a failure under `required`).

**Maintainer workflow.**

```sh
minisign -G -p minisign.pub -s minisign.key     # once; keep minisign.key private and offline
pipishrimp plugin pack ./my-plugin --out registry/packages --base-url packages --index registry/index.json
minisign -S -s minisign.key -m registry/packages/my-plugin-1.2.0.tar.gz -t "my-plugin 1.2.0"
pipishrimp plugin pack ./my-plugin --out registry/packages --base-url packages --index registry/index.json \
    --signature registry/packages/my-plugin-1.2.0.tar.gz.minisig
```

**Not done yet.** No embedded project key (the list is empty, so a stock install trusts nothing and `if_present` shows
the `not verified` line for signed packages); key rotation and revocation (users remove and add keys by hand; there is no
revocation list, expiry or key-id pinning per plugin); the index itself is not signed (a malicious index can still withhold signatures, list other permissions or packages, hide
newer versions or offer an older, validly signed version; only `required` closes the "strip the signature" hole, and the
package's own `plugin.toml` must match the entry, which stops one signed package being passed off as another); rollback
protection beyond the update guard; evaluating signatures in `plugin update --check` (they are evaluated when an update is
applied).

Not built in phase 1: registry/network install, `update`, suggestions (phase 2); tool providers and session-control
plugins (phases 4-5). MCP servers came with phase 3, below.

## Phase 3 as built

MCP-server plugins on a reusable process supervisor. User guide: `docs/cli-plugins.md` ("MCP server plugins").

**Manifest.** `[[mcp_servers]] {name, command, args[], env{}, tools?[{name, read_only?, risk?}], timeout_secs?}`
(`plugins/src/mcp.rs`). `command` with a `/` is a package-relative file (must exist, executable, inside the package,
no `..`, no symlinks: same `inside()` check as skills), otherwise a bare name resolved on PATH by us (never a
shell). `{workdir}` and `{plugin_dir}` are expanded in one pass in args and env values only. Caps: 8 servers per
plugin, name `^[a-z0-9][a-z0-9-]{0,31}$`, 32 args of 1024 chars, 32 env entries, 128 declared tools, timeout 1..=300
(default 60). The install consent lists each server (command + args, env keys, declared tools) under "each starts a
background process on your machine" and the closing text says the plugin is not sandboxed. `PluginRegistry::mcp_servers()`
returns the servers of enabled plugins that passed the checksum/manifest checks (tampered, disabled, removed or
`--no-plugins`: none).

**Supervisor** (`plugins/src/supervisor.rs`, reused by phase 4). `PluginProcessSpec {plugin, name, command, args, env,
pass_env, cwd, timeout, log_path}` and `Supervisor::new(spec, SupervisorOptions {policy, env_source, pre_spawn})`:

- exec directly, never a shell; environment cleared then `PATH HOME LANG LC_ALL TERM TMPDIR` + manifest `env` + the
  parent variables listed in `permissions.env` (`scrubbed_env`, unit-tested including a real child's `env` output);
  cwd = session work dir; own process group (unix), killed as a whole on `stop`, drop and `shutdown_all()` (called
  by the CLI before exit); on Windows `WINDOWS_BASE_ENV` is added, the child gets a hidden console of its own
  (`CREATE_NO_WINDOW`: no window from the desktop app, no Ctrl+C from the CLI's terminal) and the kill is
  `taskkill /PID <pid> /T /F` while our handle keeps the pid from being reused; a bare command is looked up with
  `.com .exe .bat .cmd` (`npx` -> `npx.cmd`, never the extensionless Git Bash script next to it);
- stderr appended to `<data dir>/plugins/<plugin>/logs/<name>.log` (`RotatingLog`: 1 MiB, 2 old files) and kept as a
  short tail for error messages;
- lazy: nothing starts before `acquire()`. `acquire()` returns a `ProcessGuard` (exclusive use of the live process
  for one exchange; `fresh` says "run your handshake", `generation` changes on every start). The guard offers
  `send_line` (bound it with a timeout), cancel-safe `recv_line` (capped line length), `fail(reason)`;
- restart policy: a dead process is restarted on the next `acquire`; more than 3 restarts within 5 minutes mark the
  server `failed` with the last error; it then refuses to start until `reset()` or the next CLI run. One failure
  notice is available through `take_failure_notice()`. A `pre_spawn` hook runs before every (re)start (phase 3 uses it
  to re-verify the package checksum, so a plugin tampered with after the first start never starts again);
- `snapshot()` lists the supervisors of this process (`plugin info` shows it; a fresh CLI process has none, so
  `info` reports "not started").

**MCP glue** (`runtime/src/plugin_mcp.rs`). `PluginMcpToolExecutor` wraps the inner executor
(`ClientCapabilityToolExecutor(PluginMcpToolExecutor(EngineToolExecutor))` in `engine_deps`, so the orchestrator
wrapper sits on top). The registry is loaded on the first `list_tools_for` (nothing is read or started at CLI
startup, `--version` is unchanged). Because `list_tools_for` is synchronous, the first one of a session blocks the
calling thread (bounded by the server timeout: at most 120 s for the first two starts until the server has answered
once in this process, because the first start of an `npx` server downloads it, then at most 30 s, so a server that
hangs for good is given up by the restart policy within minutes) while the servers are started and
listed on a private one-thread tokio runtime that exists only when a plugin has MCP servers. Tool lists are cached
per server and refreshed whenever the server was restarted. The engine's `MCPClientManager` is **not** used: it
spawns its own child with a fixed command allow-list, no env scrubbing, process group or log capture, and it sends
`protocol_version`/reads `input_schema` in snake_case, which spec-compliant servers do not understand (only its
JSON-RPC request type is reused). The protocol subset is `initialize`, `notifications/initialized`, paged `tools/list`
and `tools/call`; server-to-client requests are answered with "method not found".

- **Names**: `<plugin>__<server>__<tool>` restricted to `[A-Za-z0-9_-]`, at most 64. A name that was shortened or that
  collides after sanitising (or equals an inner tool's name) gets `_<8 hex of sha256(plugin,server,tool)>` for every
  member of the collision, so names depend on the triple and its collision group only. Plugin tools can never shadow
  built-ins and unknown names always go to the inner executor.
- **Clamping**: not listed in the manifest `tools` table or no `read_only = true` means not read-only; unlisted is
  high risk; any not-read-only tool is at least medium; a read-only tool with no `risk` is low. Descriptions: control
  characters dropped, cut to 1 KiB, prefixed with `[plugin p / MCP server s]`. Schemas: must be an object schema
  (`type: object`, `properties` an object), at most 16 KiB and depth 24, otherwise the tool is not offered. A
  top-level `$schema` is dropped (Playwright MCP and Chrome DevTools MCP put it on every tool: ~1.5 KB per server in
  every request, and some providers' schema checks have refused it).
- **Offered on demand**: when the plugin ships skills, its tools carry `ToolSpec::deferred = <plugin>`. The core
  offers a deferred tool once its key is on in the session: `load_skill` returns `ToolOutput::activates =
  [<plugin>]`, and calling a tool turns its key on (so does a call found in the stored history, after a restart
  too). The key goes on for the next model request of the same turn. A turn with an explicit tool allowlist offers
  its tools at once. Servers still start when the turn starts.
- **Execution**: only through the core's `PermissionGate` (the executor never decides). Calls honour the turn's
  cancellation (the call is abandoned and the server keeps running; a later stale reply is skipped by request id) and
  the per-call timeout (server stopped, restarted on the next call). Results: text blocks joined, images/binary
  described, capped at 64 KiB, wrapped in `<plugin-tool-output>` with an "untrusted third-party data" header and the
  closing tag escaped. A longer text is cut after its last whole line and kept whole in `cut_replies.rs` (4 MiB, 8
  newest per process, keyed by session); a note outside the wrapper gives its id. `read_cut_output {id, offset?,
  find?}` (read-only, low risk, listed with the plugin tools) reads on 64 KiB at a time from a byte offset, or
  returns the lines that contain `find` (case-insensitive) with two lines around each, in the same wrapper. Browser
  snapshots of big sites are 60 to 130 KB, and their main content comes after the 64 KiB mark. `isError` becomes an error result; a crash, timeout or failed server gives a model-readable
  error telling it not to retry.
- **Notices**: `ToolExecutor::take_notices()` (default empty; wrappers delegate) is drained by the runtime after tool
  listing and after every tool call into `status_update` events prefixed `plugin: `. Each server reports at most one
  notice per run (first problem or the transition to `failed`). Headless `run` prints them on stderr even with
  `--quiet`; the TUI shows them in its status line without any TUI change.
- **CLI**: `plugin info` (servers, state, log path and size, timeout, declared tools), `doctor` ("mcp servers" and one
  line per server: command resolves / file present, executable, inside the package; warns when `permissions.env` asks
  for credential-like variables; never starts anything).

**Limits.** The supervisor is unix-first (process groups, `ps` in tests); on Windows the tree kill and the `.cmd`
launcher path are covered by a Windows build of the unit tests run under Wine, not by CI. A server is started
per working directory it is called with (normally one). `plugin enable/disable` and plugin changes take effect on
the next CLI start. Only the `tools` capability is used (no resources, prompts, sampling or list-changed
notifications). A server whose first start fails transiently is retried by later turns until the restart budget is
spent. Plugins are not sandboxed (decision): an MCP server can read and write anything the user can.

## Phase 4 as built

Tool-provider plugins: a plugin ships an executable that the core spawns through the phase-3 supervisor and talks
to over **that child's stdio**, in the core protocol's restricted Plugin role (core-protocol.md section 9). The
extension points "tool providers" (v2) and "session-control plugins" (v3) are one mechanism: the same connection
offers tools (`initialize`) and, with `may_create_sessions`, drives sessions. User guide and the exact handshake:
`docs/cli-plugins.md` ("Tool provider plugins"); template and fixture:
`pipishrimp-plugins/tests/fixtures/echo-provider/` (python3).

**Manifest** (`plugins/src/tool_provider.rs`). `[[tool_providers]] {name, command, args[], env{}, timeout_secs?,
session_scoped?, may_create_sessions?, max_permission_mode?, tools?[{name, read_only?, risk?}]}`. Name, command
resolution (package-relative executable inside the package, no `..`, no symlinks, or a bare PATH name), `args`,
`env`, placeholders, caps and `tools` validation are the code of `[[mcp_servers]]` (`mcp::validate_process_fields`,
`resolve_command_str`, `substitute`; the MCP functions are thin wrappers now). Additions: `{platform}` in `command`
(`<os>-<arch>`: `macos-aarch64`, `linux-x86_64`, ... from `std::env::consts`; must be a package path; install fails
with `no usable build for this platform (...)` when this platform's file is missing); `max_permission_mode` defaults
to `ask`; `session_scoped` requires `may_create_sessions`. **One provider per plugin** and the plugin name must be a
valid, non-reserved namespace (`^[a-z0-9][a-z0-9-]{0,31}$`): the plugin name is the `PluginScope` name and so the
tool namespace `<plugin>__<tool>` (the scope name rule is stricter than the plugin name rule, which is why this is
checked at manifest time); the provider `name` only labels the process (logs, `plugin info`) and must differ from
the MCP server names of the same plugin. The install consent lists the provider (command and args, env keys,
declared tools) under "each starts a background process on your machine and offers tools to the model", plus the
`can start model sessions on your behalf (...; max permission mode: X)` line when `may_create_sessions`.
`PluginRegistry::tool_providers()` exposes the providers of enabled, checksum-verified plugins (tampered, disabled,
removed or `--no-plugins`: none).

**Host** (`runtime/src/plugin_provider.rs`). `PluginProviderHost` wraps the inner executor in `engine_deps`
(`ClientCapabilityToolExecutor(PluginProviderHost(PluginMcp(Engine)))`). `SessionRuntime::new` hands every executor a
weak runtime handle (`ToolExecutor::bind_runtime`, delegated by all wrappers) which the host needs to serve
connections on the shared runtime. Lazy exactly like phase 3: the first `list_tools_for` loads the registry, starts
one controller task per provider on a private multi-thread runtime (it exists only when a plugin has a provider) and
waits, bounded by the provider's timeout (max 30 s), until each finished `initialize` or ended up failed. Per
provider the controller:

1. `Supervisor::acquire()` (scrubbed env, session work dir, own process group, log rotation, restart policy,
   `pre_spawn` checksum re-verification shared with MCP via `reverify_hook`);
2. builds the `PluginScope` **from the manifest only** (`scope_for`: name = plugin, `may_create_sessions`,
   `may_provide_tools = true`, no orchestrator, `max_permission_mode` = manifest or `ask`,
   `force_session_scoped_tools` = manifest `session_scoped`; a new core field so the child cannot widen visibility);
3. runs a **pump** holding the `ProcessGuard`: lines are forwarded between the child and an in-memory duplex served by
   `serve_plugin`. The pump (a) rewrites the child's `initialize` so that its `readOnly`/`risk` claims are replaced by
   the manifest `tools` table (unlisted: neither, so not read-only and high risk, then the core clamps), (b) notices
   when `initialize` was answered (provider "connected") or refused, (c) enforces `timeout_secs` per
   `capability.invoke`: it answers the core with a JSON-RPC error and sends the child `capability.cancel`
   (the core's own timeout, 120 s, applies when `timeout_secs` is absent);
4. when the child dies the pump ends, the pipe closes (the core fails the in-flight call, cancels the turns of the
   child's sessions, detaches its tools), the supervisor records the crash, and after a backoff (250 ms doubling,
   max 16x) the controller starts it again and connects it again (tools re-attach through the new `initialize`).
   More than 3 restarts in 5 minutes: `failed`, no more restarts, ONE `plugin:` notice (same
   `take_notices` -> `status_update` mechanism). A provider whose command cannot be resolved, whose `initialize` was
   refused or never arrived (after the wait budget) also gives one notice. Transient crashes give none.

`Supervisor::new_with_kind` names the process in messages ("tool provider"). Shutdown: `shutdown_all()` at CLI exit
(unchanged), `PluginProviderHost::shutdown()` and drop of the host stop providers gracefully then kill the group.
Tool calls themselves are the core's `ClientCapabilityToolExecutor` provider path, so the `PermissionGate` runs before
each call with the clamped metadata, cancellation/disconnect/late answers behave as in core-protocol.md section 5.

**CLI.** `plugin info` shows each provider (state, build for `{platform}`, log, namespace and visibility, session
rights and ceiling, timeout, declared tools); `doctor` has a "tool providers" section (command resolves for this
platform, executable, inside the package, credential-like `permissions.env`; never starts anything); `plugin list`
counts providers in PROVIDES.

**Registry.** Installable from a registry, see "Provider plugins from a registry (as built)" below.

**Limits.** Unix-first (see the MCP limits for Windows). The provider process is started once per CLI run
with the CLI's working directory (`ensure_started` has no per-session work dir, unlike MCP's per-workdir handles).
The provider connection and the turns its sessions run use the private runtime, not the main one. A provider's output
line is capped at 4 MiB (longer: the provider is treated as crashed); request lines over 1 MiB are refused by the core.
The connection (and so the host and the runtime) is kept alive by the provider's own tasks until `shutdown()` or
process exit. Plugins are not sandboxed (decision).

**Not shipped.** Browser as an official plugin (the `browser` capability stays a client capability); the orchestrator
extracted into a plugin (it still lives in the core).

### Provider plugins from a registry (as built)

Mirrors `provides.mcp_servers`. **Index** (`plugins/src/index.rs`): `provides.tool_providers: [name]` (serde default,
omitted when empty, so existing indexes and `packaging/plugin-registry/index.json` are unchanged; caps and name
syntax as `mcp_servers`; counts towards "provides nothing") and `provides.provider_rights: {name: {may_create_sessions:
bool, max_permission_mode: "deny"|"allow-read-only"|"ask"|"allow-all"}}`. Decision: rights are advertised **per
provider name** (a plugin has one provider today, the shape keeps working if that cap is lifted), they live inside
`provides` so `IndexVersion::describe_manifest` and `plugin pack` fill everything from the manifest, and the index
validator requires exactly one rights entry per advertised name. A manifest without the fields advertises
`may_create_sessions: false`, `max_permission_mode: "ask"` (the manifest defaults).

**Cross-check.** `check_manifest_matches` no longer refuses providers; it requires the manifest's provider names to
equal the advertised ones (a package declaring providers the index did not advertise, or the reverse, is refused) and
the rights to be equal, with messages naming both sides. All other checks are unchanged.

**Consent.** `ConsentView` carries `providers` (lines) and `provider_count` next to `mcp`/`mcp_count`;
`consent_text_with_providers` is gone, `consent_text` reads the view, and `consent_summary_signed` fills it from the
manifest. `entry_consent_text` (CLI pre-download text and the TUI offer's second question) shows, per provider,
`<name> (command and arguments are shown once the package is downloaded)`, the advertised rights line
(`can start model sessions on your behalf (max permission mode: ...) (as advertised by the registry)` or `cannot start
model sessions`) and a closing line that provider plugins may start model sessions on the user's behalf and that the
exact limits are shown after download. Because the rights are in the pre-download text and verified against the
manifest, the TUI path (one consent, no second prompt after the download) never installs something whose rights the
user was not shown; the CLI path additionally prints the full manifest consent and asks after the download.

**Update.** `plan_updates` marks `permissions_changed` when the installed manifest's provider rights differ from the
index entry's; `apply_update` compares installed and downloaded manifests (names, `may_create_sessions`,
`max_permission_mode`) and treats any difference as a permissions change: the diff (`+ tool provider`, `~ tool
provider ... (was: ...)`, `- tool provider`) is printed and the question is asked even if the permission lists are
equal. `--yes` skips only the question; the signature guard is unchanged.

**Limits.** The command line, env and declared tools of a provider are not in the index (only names and rights), so
they are first shown after the download; changing only those between versions does not trigger the update question
(same as MCP servers). Not sandboxed (decision).
