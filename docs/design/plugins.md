# Plugins

Status: agreed design. Phases 1 and 2 are implemented (see "Phase 1 as built" and "Phase 2 as built" at the end); later phases are not.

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
  persistent server list (`mcp-servers.json`). A plugin that ships an MCP server reuses all of it.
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

v2:
4. **Tool providers**: a plugin process that connects over stdio and answers `capability.invoke`,
   with a manifest-declared tool list. Browser becomes the first official one.

v3:
5. **Session-control plugins**: an external client that connects to the core with a scoped token
   and drives sessions through the normal protocol (`session.create`, `turn.send`, events). The
   orchestrator can then live outside the core: it exposes `spawn_agent` etc. as a tool provider
   and runs workers as ordinary sessions. The scoped token cannot call `config.set`/provider/keychain
   methods.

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
- What we can really enforce in v1: process env scrubbing (a plugin process never inherits the
  provider API key or any `*_API_KEY`/token env var unless listed in `permissions.env`), working
  directory, timeouts, output size limits, log capture, kill on exit, and the normal permission
  gate on every plugin tool call. Filesystem/network permissions are **declared and shown but not
  sandboxed in v1** (a macOS `sandbox-exec` profile and Linux landlock are phase 4). This must be
  stated plainly in the consent text: "this plugin runs with your user permissions".
- Plugin tool calls go through the same `PermissionGate` as built-ins; tool results are untrusted
  data like any tool result.
- Skills and command templates are trusted **at install time** (the user chose them), but they are
  injected inside a delimited block with the same "cannot grant permissions" preamble used for
  project context files.

## Installing and discovering

Sources, in order of trust:
1. **Registry index** (default): a JSON file in a GitHub repo (`pipishrimp-plugins`) mapping a plugin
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
- v3 adds `plugin.connect` returning a scoped token for session-control plugins.

## Orchestrator and browser as plugins (migration)

- Orchestrator is built into the core first (in progress) so the feature ships and the core hooks
  stay honest. It is structured as a separate module behind one `OrchestratorToolExecutor` seam; once
  session-control plugins exist (v3) the same logic moves out and the built-in copy is removed.
- Browser already works as a client capability; making it the first official tool-provider plugin
  mostly means moving the tool specs from the core into a manifest.

## Security considerations

| Risk | Mitigation |
|---|---|
| Malicious plugin code runs with the user's permissions | explicit consent with plain wording, no install scripts, checksum pinning, no auto-update of code, sandboxing in phase 4 |
| Supply chain (compromised registry or release) | sha256 in the index, lockfile pins version+checksum, update shows a manifest/permissions diff, optional signatures (minisign) in phase 4 |
| Credential theft | process env scrubbing, keychain/provider config never exposed to plugins, scoped tokens for session-control plugins |
| Prompt injection via plugin text | delimited blocks + "data, cannot grant permissions" preamble, caps, escaping of closing tags |
| Tool name shadowing / privilege laundering | namespaced names, core clamps manifest risk, same permission gate and path/command safety checks |
| Turbo mode multiplies the above | installs always need consent; plugin tool calls are gated like built-ins; `--no-plugins` and `PIPISHRIMP_NO_PLUGINS=1` disable all plugins for a run |

## Phases and acceptance

1. **Format + loader + skills/commands** (smallest useful slice): `plugin.toml` parser with
   validation, local-path install, `plugin list/enable/disable/remove`, skills and commands visible
   in TUI/headless, `--no-plugins`, tests for manifest validation and namespacing.
2. **Registry install + consent + suggestions**: index client with checksum verification, consent
   UX, lockfile, `plugin search/info/update`, embedded suggestion hints and the TUI offer flow.
3. **MCP server plugins**: lazy lifecycle on top of the existing engine MCP client, env scrubbing,
   `doctor` checks, restart policy.
4. **Tool providers + hardening**: stdio provider protocol (capability reuse), browser as first
   official plugin, macOS/Linux sandbox profiles, signatures.
5. **Session-control plugins**: scoped tokens, orchestrator moved out of the core.

Each phase is independently shippable and must not regress startup time or idle memory with zero
plugins installed (measured in CI: `--version` time and idle RSS are the budget).

## Open questions

- Where the registry lives (a GitHub repo is the simplest; needs an owner and a review policy).
- Whether to accept Claude Code / pi style packages directly (skills are compatible as `SKILL.md`;
  extensions are not).
- Signing keys and who holds them.
- Windows support for tool providers and sandboxing.
- Whether `plugin` or `ext` is the better command name (this doc uses `plugin`).

## Phase 1 as built

Crate `pipishrimp-plugins` (format, install/state, registry), used by `pipishrimp-runtime`
(`plugin_skills`: the `<available-skills>` block and the `load_skill` tool) and `pipishrimp-cli`
(`plugin` subcommand, `--no-plugins`, headless expansion, doctor). User guide: `docs/cli-plugins.md`.

**Manifest accepted.** `plugin.toml` with `[plugin]` (name `^[a-z0-9][a-z0-9-]{0,63}$`, semver `version`,
optional description/authors/license/homepage), optional `[compat]` (`pipishrimp` semver range checked against
the running CLI, `protocol` must equal 1), `[[skills]] path`, `[[commands]] name` (`^[a-z][a-z0-9-]{0,31}$`) +
`file` (`.md`), optional `[permissions]` (fs_read, fs_write, network, exec, env: parsed and shown, not enforced).
At least one skill or command is required. Unknown keys are errors. `[[mcp_servers]]` and `[[tool_providers]]`
are recognised and rejected with "not supported in this version", so nothing half-works.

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
`size` (1 byte to 10 MiB) and a non-empty `provides`. Unknown fields are ignored (forward compatibility), except
inside `permissions`, where an unknown permission kind is an error so that nothing the user should be told about is
silently dropped. Caps: 500 plugins, 100 versions per plugin, 500 chars of description, 2048 of url, 50 entries of
200 chars per permission list, 20 entries of 100 chars per suggest list. Duplicate plugin names and duplicate
versions are errors. Decisions: `updated` is optional; `provides` lists skill directories and command names (not just
counts) so consent can name them; `compat` fields are optional (absent = any), as in the manifest. `url` may be an
absolute https URL or relative to the index location; a `file://` package URL is accepted only when the index itself
is local (a remote index can never make the CLI read local files).

**Registry location.** env `PIPISHRIMP_PLUGIN_INDEX` > `config.toml` `[plugins] registry` (additive; older files load,
the table survives onboarding persist and logout like `[orchestrator]`) > the default constant
`https://raw.githubusercontent.com/mammut001/pipishrimp-plugins/main/index.json` (not published yet: a 404 or network
failure on the default says so and how to use another registry). Values: https URL, file path or `file://` URL.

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

**Suggestions.** `crates/pipishrimp-plugins/data/suggestions.json` (embedded with `include_str!`) holds hints for
`docs-skills` (`review`), `orchestrator` (`orchestrate`, `agents`), `browser` (`browse`, `browser`) and `mcp-tools` (`mcp`),
clearly marked as hints; suggesting needs no network. Only `commands` trigger an offer in this version (`keywords` and
`file_globs` are carried but unused). A command that is a built-in is never "unknown", so the orchestrator hints stay dormant
until it leaves the core. Offer flow in the TUI (`tui/offer.rs`, a pure state machine tested with a fake installer):
unknown `/cmd` matching an uninstalled plugin that is not in `plugins.toml` `[suggestions] dismissed` and was not offered this
session -> one-line offer `[y/N]` -> `y`: background fetch of that index entry with a visible "fetching" notice -> consent
summary (version, source, provides, permissions, "runs with your user permissions") and a second y/N -> `y`: background
download + install -> plugin registry reloaded (`ContextLoader::reload_plugins`), catalog extended, skills block present in
the next turn's system prompt, and the original input runs as the now-known command. `n`/Esc/Enter at the first question
writes the dismissal; at the second it only cancels (decision: not remembered). Never auto-installs; nothing is fetched before
the first `y`; one offer at a time; all failures (offline, unreachable, bad index, install error) become one notice line.
Headless `run "/review x"` prints a one-line stderr hint (not with `--quiet`, `--no-plugins` or when installed) and sends the
text unchanged. `/plugins` lists installed plugins with state.

**Not done yet.** Signatures (index and packages are checked by sha256 only, from a location the user configured, and the index
itself is unauthenticated: whoever controls it controls what is offered); sandboxing of the declared permissions; MCP-server and
tool-provider plugin kinds (phases 3-5); keyword and file-glob suggestions; `/plugins search` and in-chat update/remove;
`plugin.*` protocol methods and the desktop UI; installs from a repository or tarball URL outside a registry; the real registry
repository (`mammut001/pipishrimp-plugins` does not exist yet).
