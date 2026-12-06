<div align="center">

# Pipi-Shrimp Agent · 皮皮虾助手

**A local-first coding agent: a Rust CLI, plus a small desktop window onto it.**

Rust · Tokio · Tauri 2 · React/TypeScript · Multi-provider LLMs · Tool calling · Multi-agent orchestration

[Website](https://pipi-shrimp-agent.vercel.app) · [CLI guide](docs/cli-install.md) · [License](LICENSE)

</div>

---

## What it is

`pipishrimp` is the product. It is a terminal agent that reads and edits your project, runs commands,
and asks before it does anything destructive. Everything lives in the Rust core: providers, tools,
sessions, permissions, context files, plugins, the orchestrator and the price table.

The desktop app is a thin client of the same core (`pipishrimp serve`). It shows the same sessions,
asks the same permission questions and runs the same slash commands, so there is only one place where
behaviour is defined.

<p align="center">
  <img src="docs/images/cli-orchestrator.png" alt="pipishrimp in the terminal: a main agent fanning out to worker agents" width="860">
</p>

```text
pipishrimp (TUI / run)      PiPi Shrimp desktop
          \                    /
           pipishrimp-core (serve: JSON-RPC over stdio)
                    |
           pipishrimp-engine (providers · tools · SQLite sessions)
```

## What it can do

- **Multi-provider LLMs**: Anthropic, Gemini, MiniMax and OpenAI-compatible endpoints, with streaming and tool calls.
- **Local tools**: shell, files, grep/glob, code execution, MCP servers.
- **Permissions**: ask, auto-edit or allow-all; destructive commands are always flagged.
- **Project context**: `AGENTS.md` / `CLAUDE.md` are loaded like the TUI does (`pipishrimp context`).
- **Orchestrator mode**: a strong main model hands reading and coding to cheaper worker agents. `/orchestrate`
  opens a panel to pick the main model, the default worker model and a model per role from the provider's live list;
  you can name your own sub-agents (`tester`, `runner`, ...) with their own role, model and prompt. The terminal shows
  the main node fanning out to its workers, live, and Enter (or a click, with `/mouse on`) opens what one worker is doing.
- **Goals**: `/goal <condition>` keeps working until the condition is met (at most 20 turns).
- **Usage and cost**: `/usage` shows tokens, how much came from the provider's prompt cache and an estimated cost,
  with a colour for each kind (input, output, cached) and a bar for the cache share. The price table is built in; `pipishrimp pricing update` refreshes it.
- **Prompt caching**: the tool catalog, the system prompt and the conversation prefix are cached on Anthropic, so a
  long task or a second session re-reads them at a fraction of the price.
- **Headless runs**: `pipishrimp run "…" --accept "cargo test"` exits 0 only if the check passes.
- **Research loop**: `pipishrimp research` tries one change after another in git worktrees until the metric plateaus. See `docs/cli-research.md`.
- **Plugins**: skills and slash commands (`pipishrimp plugin`). See `docs/cli-plugins.md`.
- **Browser control**: `/browse <task>` gives the agent a Chrome window it can read and click (Playwright MCP);
  `/chrome <task>` uses your own Chrome instead. The first use offers to install the plugin (or run
  `pipishrimp plugin install browser`). Models that read images also see the screenshots they take. See
  `docs/design/browser-automation.md`.

## Quick start

### CLI

Homebrew (macOS and Linux):

```bash
brew tap mammut001/tap
brew trust mammut001/tap   # recent Homebrew refuses formulae from taps you have not trusted
brew install pipishrimp
pipishrimp                 # first run walks you through provider setup
```

Prebuilt tarballs for macOS and Linux are on the [releases page](https://github.com/mammut001/pipi-shrimp-agent/releases)
(tags `cli-v*`). From source:

```bash
git clone https://github.com/mammut001/pipi-shrimp-agent.git
cd pipi-shrimp-agent
tools/dev-install-cli.sh   # builds, signs and links `pipishrimp`
```

More in the [CLI guide](docs/cli-install.md): permission modes, sessions, goals, usage and cost, orchestrator mode.

### Desktop app

Requirements: Node.js 18+, pnpm, a Rust toolchain and the Tauri platform prerequisites.

```bash
pnpm install
pnpm run tauri:dev     # or: pnpm run tauri:build
```

The app uses the provider and model saved by the CLI. Run `pipishrimp` once first. A development build
only talks to the installed, signed CLI (`tools/dev-install-cli.sh`, or `PIPISHRIMP_BIN`), so macOS asks
for keychain access once instead of after every rebuild.

To work on the UI in a plain browser against a real core, see `tools/dev/README.md`
(`pnpm dev:core` + `pnpm dev`).

## The desktop app

One window: sessions grouped by folder on the left, the chat in the middle, and the agents panel on
the right when orchestrator mode is on: the main node and its workers as a graph, each with a live state;
click a worker to see what it is doing. The composer takes the CLI's slash commands:

<p align="center">
  <img src="docs/images/desktop-chat.png" alt="The desktop app: sessions, chat and composer" width="49%">
  <img src="docs/images/desktop-orchestrator.png" alt="The desktop app in orchestrator mode with the agents panel" width="49%">
</p>

<sub>The screenshots show a scripted demo (a fake provider with canned replies, so the tests and files in them are not
real work), made to show the layout: the terminal shots above and these desktop shots.</sub>


| Command | What it does |
| --- | --- |
| `/new`, `/resume`, `/rename` | Start, reopen or rename a session |
| `/model [id]` | Show or switch the model (saved to the CLI config) |
| `/goal <condition>` | Keep going until the condition is met |
| `/compact` | Summarise the conversation to free context |
| `/usage` | Tokens and estimated cost for this session |
| `/context`, `/plugins`, `/provider` | Same output as the CLI commands |
| `/orchestrate on\|off`, `/agents` | Orchestrator mode and the agents panel |
| `/retry` | Reconnect with the provider saved by the CLI |
| `/browse <task>`, ... | Slash commands of installed plugins, expanded by the CLI |

Provider keys never pass through the UI: set them with `pipishrimp login`.

## Project layout

```text
src/                       desktop UI (React + zustand)
├── core/                  CoreClient: JSON-RPC to `pipishrimp serve`, Tauri and dev-bridge transports
├── lib/                   transcript reducer, slash commands, goal loop, pricing, formatting
├── store/                 app state and the orchestrator store
└── ui/                    Sidebar, Chat, Composer, Settings, orchestrator graph

src-tauri/
├── src/                   desktop shell: spawns the core, relays JSON-RPC, runs allowlisted CLI commands
└── crates/
    ├── pipishrimp-cli/       the `pipishrimp` binary (TUI, run, research, serve)
    ├── pipishrimp-core/      session runtime and the stdio protocol server
    ├── pipishrimp-protocol/  wire types shared with the UI
    ├── pipishrimp-engine/    providers, tools, MCP, SQLite persistence
    ├── pipishrimp-runtime/   agent loop
    └── pipishrimp-plugins/   plugin registry and loader
```

## Documentation

- [Installing and using the CLI](docs/cli-install.md)
- [Core protocol](docs/design/core-protocol.md)
- [How the desktop app sits on the CLI](docs/desktop-on-cli.md)
- [Orchestrator mode](docs/design/orchestrator-mode.md)

## License

Apache License 2.0. See [LICENSE](LICENSE).
