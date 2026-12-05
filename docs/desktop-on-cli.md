# The desktop app runs on top of the pipishrimp CLI

The `pipishrimp` CLI is a standalone product (released as `cli-v*`, usable without the desktop app). The desktop
app is a **display and control layer** on top of it:

- It spawns the bundled `pipishrimp serve` (Tauri `externalBin`, built by `pnpm run build:sidecar`) and talks to it
  with JSON-RPC over stdio (`docs/design/core-protocol.md`, TypeScript client `src/services/core/CoreClient.ts`).
- Chat turns, headless/workflow runs and the orchestrator run in the core when the flag `useCliCore` is on, which is
  the default inside the Tauri app (`src/services/core/cliCoreSeam.ts`).
- The CLI is the single source of truth for the provider and key (`pipishrimp config export`), the orchestrator
  settings (`config.get` / `config.set` key `orchestrator`) and the model list (`models.list`: the core fetches it
  with the key it already holds; a webview cannot call provider APIs).
- The desktop offers capabilities TO the core (browser tools through the capability registry) and shows what the
  core emits (orchestrator workers, costs, usage).

## Shared state

| What | Where | Rule |
| --- | --- | --- |
| SQLite database | `<data_local_dir>/pipi-shrimp-agent/data.db` (or `$PIPI_SHRIMP_DATA_DIR`) | shared by the CLI, the sidecar and the desktop (in-process). A build refuses a database written by a **newer** schema (never destructive); older data is migrated in place inside one `BEGIN IMMEDIATE` transaction after a consistent backup. |
| Keychain item | service `com.pipishrimp.agent`, account `provider-api-key:<id>` | shared; `pipishrimp logout` also signs the desktop out |
| Config | `<config_dir>/pipishrimp/config.toml` | the CLI's; the desktop edits only the `orchestrator` key, through the core |

## Protocol handshake

`initialize` negotiates a version range (client `protocolVersion` + optional `minProtocolVersion`); the result has
`minProtocolVersion`, `maxProtocolVersion`, `schemaVersion` and `coreVersion`. A mismatch names both ranges.

## What is still NOT display-only (audit of 2026-12-05)

Roughly 7-9k lines of TypeScript and about 2.5k lines of desktop Rust commands duplicate what the core does. With the
core flag on they are mostly unreachable, but they are not gone:

| Area | Size | State | Needed to retire it |
| --- | --- | --- | --- |
| Legacy chat engine (`src/core`: QueryEngine/queryLoop/SessionRuntime) and its tool executor (`chatToolExecution` etc.) | ~5k LOC | dead when the flag is on | make the flag impossible to switch off silently, then delete; ~16-20 tests to rewrite |
| Telegram (`src/services/telegram`, `commands/telegram.rs`) | ~1.3k + ~1k | runs the legacy loop (it passes `resolveWorkDir`/`pipiOutputDir`, which force the legacy path) | resolve the folder before the turn and pass `projectFolder`; probably no protocol change |
| Session-goal completion gate (`sendMessageAction`, `services/sessionGoal`) | ~270 LOC | TypeScript runs the acceptance commands and repairs | use the core's `acceptCommands` / `run.start` |
| One-shot LLM helpers (memory recall/extraction, compaction, goal evaluator, browser-result summary) | small | direct provider calls with a key from the settings store | a new `llm.complete` RPC (text-only turn, no session) |
| Native browser agent (`nativeBrowserAgent`, `browserAgent*`) | ~2k LOC | its own step loop with direct provider calls | rewrite as a core turn with the browser capability tools, or keep the UI and send its LLM calls through `llm.complete` |
| TS sub-agents (`multiagent/subagent.ts`, the `Agent` tool) | ~200 LOC | legacy | the core's `spawn_agent` orchestrator replaces it; delete |

The desktop builds a system prompt (memory context, project `core.md`, goal, mode) in `sendMessagePreparation.ts`.
The persona, the output folder, the session goal, the recalled memories and `core.md` all reach the core as
`systemPromptSuffix` (`src/services/core/desktopPromptSuffix.ts`, `turnPromptContext.ts`). Unit-tested only, not yet
run inside the real desktop app.

Unverified: whether a desktop chat and its core session both show up in the sidebar (both are rows of the shared
database), and whether anything in the core-on path still reaches the legacy tool executor at runtime.
