# pipishrimp plugins

Plugins add **skills** (instructions the model can load on demand) and **slash commands** (prompt
templates) to the CLI. In this version plugins are prompt text only: nothing in a package is ever
executed and there are no install scripts. They can be installed from a local directory or from a
**registry** (a static `index.json` plus packages). Design: `docs/design/plugins.md`.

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

## Commands

| Command | What it does |
|---|---|
| `plugin install <name>[@version] [--yes] [--force]` | Install from the registry: resolve the highest version compatible with this CLI and protocol (or the named one), download, verify the sha256 from the index (a mismatch aborts before anything is extracted), cross-check the package's `plugin.toml` against the index entry, then the same consent summary and `[y/N]` as a local install. If `<name>` is also an existing directory, the directory wins (a note says so). |
| `plugin search [term]` | Table of registry plugins: NAME, LATEST (highest compatible version), INSTALLED (your version or `-`), DESCRIPTION. `term` matches name, description and keywords. |
| `plugin info <name>` | For an installed plugin: manifest summary, status, declared permissions, and (when it came from the registry) the registry's versions and compatibility. For a plugin that is not installed: the registry entry (provides, permissions, versions, compat). |
| `plugin update [name] [--check] [--yes]` | Compare installed registry plugins with the registry. `--check` only prints. An update whose declared permissions are **identical** proceeds after a one-line notice (also without a terminal); an update that **changes permissions** prints a permission diff and asks, also in turbo mode (`--yes` skips only the question; without a terminal and without `--yes` it refuses, exit 2). The old version stays until the new one is verified and active; any failure restores the previous state. A disabled plugin stays disabled. Plugins installed from a local directory or `--link` are skipped. |
| `plugin refresh` | Fetch the registry index now and update the cache. |
| `plugin pack <dir> [--out <dir>] [--base-url <url>] [--index <file>]` | Validate a plugin and write a deterministic `<name>-<version>.tar.gz` (sorted entries, fixed mtimes and ownership, so the same sources always give the same bytes), print its sha256 and the registry entry JSON; `--index` merges the entry into an `index.json`. For maintainers; see "Publishing". |
| `plugin install <dir> [--link] [--yes] [--force]` | Copy `<dir>` into `<data dir>/plugins/<name>/<version>/`. Always prints the consent summary (provides, declared permissions, "runs with your user permissions", prompt-text-only note) and asks `[y/N]`, also in turbo mode. `--yes` skips only the question. With no terminal on stdin and no `--yes` it refuses (exit 2). `--link` symlinks instead of copying (development; not checksum-checked). Re-installing the same version needs `--force`. |
| `plugin list` | Table: NAME, VERSION, ENABLED, PROVIDES, SOURCE; problems are listed below it. |
| `plugin info <name>` | Manifest summary, status, declared permissions. |
| `plugin enable <name>` / `disable <name>` | Toggle in `plugins.toml`. |
| `plugin remove <name>` | Delete the plugin directory and its state/lock entries; nothing else. |
| `--no-plugins` (global) or `PIPISHRIMP_NO_PLUGINS=1` | Load no plugins for this run: no skills, no commands, no `load_skill`. |
| `--offline` (global) or `PIPISHRIMP_OFFLINE=1` | Plugin commands never touch the network: the registry index comes from the cache only, packages can only come from a local registry. |

### Where the registry is

In order: env `PIPISHRIMP_PLUGIN_INDEX`, then `config.toml`, then the built-in default
(`https://raw.githubusercontent.com/mammut001/pipishrimp-plugins/main/index.json`, **not published yet**:
until it is, registry commands print that the registry is not published yet and how to point somewhere else).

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
unreachable registry gives a one-line message. The built-in hints cover `docs-skills`, `orchestrator`,
`browser` and `mcp-tools`. In headless mode `pipishrimp run "/review x"` prints
`hint: /review is provided by the "docs-skills" plugin: pipishrimp plugin install docs-skills` on stderr and
sends the text unchanged. `/plugins` in the chat lists the installed plugins and their state.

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

`[[mcp_servers]]` and `[[tool_providers]]` are reserved for later versions and are rejected with
"not supported in this version".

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

## Trust

Plugin text is added to the model's instructions, so install only plugins you trust. The permissions block is
what the author says the plugin needs; it is shown, not sandboxed. Plugins run with your user permissions.
Registry packages are verified against the sha256 in the registry's index, but neither the index nor the packages
are signed yet: you are trusting whoever controls the registry location you configured.

## Exit codes

`plugin ...`: 0 ok, 1 failed or declined (including an unreachable registry), 2 usage error (including refusing
to install or to apply a permission-changing update without confirmation on a non-interactive stdin). `run`: 0 ok/accepted, 1 failed/rejected, 2 usage error.
