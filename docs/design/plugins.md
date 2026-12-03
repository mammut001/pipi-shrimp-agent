# Plugins

Status: agreed design. Phase 1 is implemented (see "Phase 1 as built" at the end); later phases are not.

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
| Malicious plugin code runs with the user's permissions | explicit consent with plain wording, no install scripts, checksum pinning, no auto-update of code, sandboxing in phase 4 |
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
3. **MCP server plugins**: lazy lifecycle on top of the existing engine MCP client, env scrubbing,
   `doctor` checks, restart policy.
4. **Tool providers + hardening**: stdio provider protocol (capability reuse), browser as first
   official plugin, macOS/Linux sandbox profiles, signatures.
5. **Session-control plugins**: restricted protocol role over the child's stdio (core
   building block done), orchestrator moved out of the core.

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

Not built yet: registry/network install, `update`, suggestions, MCP and tool-provider plugins (phases 2-5).

## Signatures (building block)

Module: `pipishrimp_plugins::signature` (standalone; not yet wired into the download path). It verifies a detached
[minisign](https://jedisct1.github.io/minisign/) signature over the package bytes with the pure-Rust
`minisign-verify` crate, fully offline. No sandboxing is involved; signatures only answer "did a key I trust
publish exactly these bytes".

**Trust.** `TrustStore::embedded()` reads `crates/pipishrimp-plugins/data/trusted-keys.json` (compiled in). It ships
with an empty `keys` list and a documented placeholder for the project's future release key; only public keys are
ever committed. Users add keys with `TrustStore::with_extra(parse_trusted_keys(..)?)`; the CLI config shape is:

```toml
[plugins]
signatures = "if_present"      # off | if_present (default) | required
trusted_keys = [
  { id = "my-team", public_key = "RWQ...base64 from minisign.pub...", comment = "optional" },
]
```

**Policy** (`SignaturePolicy::evaluate` / `evaluate_file`): `off` ignores signatures (never parsed); `if_present`
(default) requires a present signature to verify (invalid = error) and allows a missing one with a notice
(`Decision::Unsigned`); with no trusted keys configured a present signature cannot be checked and the result is
`Decision::Skipped`; `required` makes a missing or invalid signature a hard error.

**Proposed additive index fields** (per version entry; both optional, ignored by older clients):

```json
{ "url": "https://.../mytool-1.2.0.tar.gz", "sha256": "...",
  "signature": "untrusted comment: ...\nRUQ...\ntrusted comment: ...\n...",
  "signatureUrl": "https://.../mytool-1.2.0.tar.gz.minisig" }
```

`signature` (inline `.minisig` text, at most 4 KiB) wins over `signatureUrl`; when neither is present the default
location is `signature_url_for(url)` (`<url>.minisig`), fetched only when the policy is not `off` and no inline
signature exists (a 404 means "unsigned").

**Maintainer workflow.**

```sh
minisign -G -p minisign.pub -s minisign.key     # once; keep minisign.key private and offline
minisign -S -s minisign.key -m mytool-1.2.0.tar.gz -t "mytool 1.2.0"
# publishes mytool-1.2.0.tar.gz.minisig next to the package; add it (or its text) to the index entry
```

Publish the public key (second line of `minisign.pub`) so users can add it to `trusted_keys`.

**Wiring (phase 2).** After download and the sha256 check, before consent/unpack:
`signature_policy.evaluate_file(entry_signature, &store, &downloaded_path)?` and show the `Decision`
(`Verified` -> "signed by <key_id>"; `Unsigned` -> notice). Update flows repeat it for the new version.
