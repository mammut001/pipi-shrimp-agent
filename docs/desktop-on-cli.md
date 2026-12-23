# The desktop app runs on top of the pipishrimp CLI

The `pipishrimp` CLI is the product (released as `cli-v*`, usable without the desktop app). The desktop app is a
**display and control layer** on top of it. It has no agent loop, no tools, no provider code and no database access
of its own.

- The Tauri shell (`src-tauri/src`, under 1k lines) spawns `pipishrimp serve` and relays JSON-RPC over stdio
  (`docs/design/core-protocol.md`). The TypeScript client is `src/core/CoreClient.ts`.
- Binary resolution: `PIPISHRIMP_BIN`, then the bundled sidecar next to the app (`pnpm run build:sidecar`), then a
  development build. Commands that touch the keychain prefer the installed CLI, because macOS ties keychain access to
  the code signature.
- The core gets `PATH` from the user's login shell (`core_bridge/login_path.rs`), as a terminal has it: an app
  opened from the Finder or the Dock only gets `/usr/bin:/bin:/usr/sbin:/sbin`, where plugin MCP servers would not
  find `npx` or `uvx`. Every `pipishrimp` process also adds its own folder at the end of `PATH`, so a shell
  command the agent runs can call `pipishrimp` (for example `pipishrimp plugin env browser
  PLAYWRIGHT_MCP_BROWSER=msedge` from the `web-browsing` skill) with the app's bundled copy.
- On Windows the core and the CLI subcommands start without a console window (`CREATE_NO_WINDOW`); what the core
  starts shares that hidden console.
- On quit (and `core_stop`) the shell closes the core's stdin and waits up to 2 s, so the core can cancel running
  turns and kill their commands; only a core that is still there is killed.
- Besides the protocol, the shell runs a short allowlist of CLI subcommands (`cli_run` in `src-tauri/src/commands.rs`):

  | Command | Used for |
  | --- | --- |
  | `config export` | provider, model and key, handed to the core with `config.set provider` |
  | `config set model <id>` | `/model <id>` and the Settings model field (saved as the CLI default) |
  | `context`, `context --prompt` | `/context`, and the system prompt for a turn (the same context files the TUI loads) |
  | `plugin list` | `/plugins` |
  | `plugin commands` | plugin slash commands for completion and `/help`, plus those of published plugins not installed yet (`installed: false`; sending one offers the install) |
  | `plugin expand </command args>` | a plugin slash command (e.g. `/browse`), expanded exactly as the TUI does; for an unknown command an uninstalled plugin provides, `{hint, plugin}` names it |
  | `pricing export` | the price table behind `/usage` and the status line cost |

- One more shell command installs a plugin, the way the TUI offers one (`plugin_install`). Typing `/browse` without
  the `browser` plugin asks "Install it?" (nothing is fetched before yes); the shell then runs
  `plugin install browser`, which prints what the plugin provides and refuses without a terminal, shows that
  summary in a native dialog, and on Install runs `plugin install browser@<version> --yes`, so exactly the version
  shown is installed. The webview can ask for an install but cannot approve one. The command then runs; the core
  picks up the plugin's tools with that turn.

- Everything else goes through the core: sessions (`session.create/resume/list/messages/rename/delete/compact`),
  turns, permission answers, `models.list`, the orchestrator config (`config.get` / `config.set` key `orchestrator`)
  and worker agents (`agent.list` / `agent.cancel`).

## What lives where

| Concern | Owner | Desktop does |
| --- | --- | --- |
| Provider and API key | CLI (`pipishrimp login`) | reads it with `config export`; never shows or stores the key |
| Default model | CLI config | `/model` writes it back with `config set model`; every turn names it, so a session's stored model is not used when a default is set |
| Sessions and history | core (SQLite) | lists them, replays them with `session.messages`; reads an idle session again when it is opened and its `updatedAt` moved (the CLI wrote to it) or the last read failed |
| Context files | CLI (`AGENTS.md`, `CLAUDE.md`) | sends `context --prompt` as the turn's system prompt |
| Permissions | core | shows the question; destructive calls get no "allow for this session" |
| Goal loop | same rules as `goal.rs` | `/goal` re-prompts until `GOAL MET`, `GOAL BLOCKED` or 20 turns |
| Orchestrator | core | `/orchestrate on|off` flips the shared `orchestrator.enabled` (other arguments change nothing; models and profiles are set in the agents panel); the agents panel shows workers |
| Prices | engine price table | `pricing export`, used only for display, with the same cache-price rules as the CLI's `/usage`; failed turns count too |

A slash command that has to wait (CLI, dialog, core) reports to, and sends its turn to, the chat it was typed in.
`/goal clear|off|stop|cancel` clears the goal. `/retry` (Settings > Reload from the CLI) keeps the open chat or draft.

The only desktop-local settings are the permission mode for new turns and the last folder/session
(`localStorage`).

## Shared state

| What | Where | Rule |
| --- | --- | --- |
| SQLite database | `<data_local_dir>/pipi-shrimp-agent/data.db` (or `$PIPI_SHRIMP_DATA_DIR`) | owned by the core; the desktop never opens it |
| Keychain item | service `com.pipishrimp.agent`, account `provider-api-key:<id>` | the CLI's; `pipishrimp logout` also signs the desktop out |
| Config | `<config_dir>/pipishrimp/config.toml` | the CLI's; the desktop writes `model` (via the CLI) and the `orchestrator` key (via the core) |

## Protocol handshake

`initialize` negotiates a version range (client `protocolVersion` + optional `minProtocolVersion`); the result has
`minProtocolVersion`, `maxProtocolVersion`, `schemaVersion` and `coreVersion`. A mismatch names both ranges.

## Removed in the 2026-12 rewrite

The desktop used to carry its own chat engine, tools, browser automation, workflows, Telegram, memory, document
skills, i18n and a Settings app. None of that had a CLI counterpart or it duplicated the core, so it was deleted.
The engine's desktop-only `browser` (Chrome CDP) and `typst` features had no other user and were removed with it.
