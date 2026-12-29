<div align="center">

**English** | [简体中文](README.zh-CN.md)

# Pipi-Shrimp Agent · 皮皮虾助手

**A local-first coding agent: a Rust CLI, plus a small desktop window onto it.**

Rust · Tokio · Tauri 2 · React/TypeScript · Multi-provider LLMs · Tool calling · Multi-agent orchestration

[Website](https://pipi-shrimp-agent.vercel.app) · [CLI guide](docs/cli-install.md) · [License](LICENSE)

</div>

**中文简介**：`pipishrimp` 是一个本地优先的编程 agent：终端里读写你的项目、运行命令，破坏性操作前先问你；
支持多家模型服务商（国内的 Kimi、智谱、MiniMax、阶跃星辰、通义千问、豆包、SiliconFlow 等，设置时可选国内或海外端点）、多 agent 编排（实时节点图）、
用量和费用统计与提示缓存。桌面端只是同一个核心的显示和控制界面。
安装：`brew tap mammut001/tap && brew trust mammut001/tap && brew install pipishrimp`。
**[完整中文说明 →](README.zh-CN.md)**

---

## Relay: hand a task to other coding agents

`pipishrimp relay` gives your task to other coding agents on this machine, one after another, in a throwaway git
worktree. After each one it runs your check, and the next agent takes over when the check fails.

```bash
pipishrimp relay "<task>"  # picks agents and runs detached; follow with relay-wait <id>
pipishrimp agents          # which agents are installed
pipishrimp relay "fix the failing test in calc.py" --chain agy,claude --accept "python3 check.py"
git merge --no-edit relay/<n>  # relay prints this line when the check passes
```

To let Claude Code, Codex or Cursor do this for you, run `pipishrimp skill install` once per machine. Then "let relay
do it" is enough.

No API key or provider setup is needed: the agents use their own logins. Details are in the
[CLI guide](docs/cli-install.md#handing-a-task-to-those-tools-pipishrimp-relay).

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

<p align="center">
  <img src="docs/images/architecture.svg" alt="Architecture: the CLI and the desktop app are two front ends of one core (pipishrimp-core), which drives the runtime, the engine and the plugins" width="860">
</p>

<p align="center">
  <img src="docs/images/architecture.zh-CN.svg" alt="架构图（中文）：命令行和桌面端是同一个核心（pipishrimp-core）的两个前端，核心驱动 runtime、engine 和插件" width="860">
</p>

## What it can do

- **Multi-provider LLMs**: Anthropic, OpenAI, Gemini, xAI Grok, DeepSeek, Groq, OpenRouter, and the Chinese providers
  Moonshot / Kimi, Zhipu GLM, MiniMax, StepFun, Alibaba Qwen, Doubao and SiliconFlow, plus any OpenAI- or
  Anthropic-compatible endpoint, with streaming and tool calls. The setup screens ("step n of 5") put the endpoint
  before the key and, for providers that run a mainland and a global platform with separate accounts, let you pick
  China or Global.
- **Working folder**: the status line shows the folder you are in; `/cd <folder>` moves to another one and
  `/cd --new <name>` starts a new project there, each with its own session, tools and `AGENTS.md`.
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

More in the [CLI guide](docs/cli-install.md): permission modes, sessions, goals, usage and cost, relay, orchestrator mode.

### Desktop app

Requirements: Node.js 18+, pnpm, a Rust toolchain and the Tauri platform prerequisites.

```bash
pnpm install
pnpm run tauri:dev     # or: pnpm run tauri:build
```

The app uses the provider and model saved by the CLI. Run `pipishrimp` once first. A development build
runs its core from `src-tauri/target/`, so before `tauri:dev` build it with
`cargo build -p pipishrimp-cli` in `src-tauri` (or set `PIPISHRIMP_BIN`). The saved key is read only through
the installed, signed CLI (`tools/dev-install-cli.sh`, or `PIPISHRIMP_BIN`), so macOS asks for keychain
access once instead of after every rebuild.

To work on the UI in a plain browser against a real core, see `tools/dev/README.md`
(`pnpm dev:core` + `pnpm dev`).

## The desktop app

One window: sessions grouped by folder on the left, the chat in the middle, and the agents panel on
the right when orchestrator mode is on: the main node and its workers as a graph, each with a live state;
click a worker to see what it is doing.

<p align="center">
  <img src="docs/images/desktop-chat.png" alt="The desktop app: sessions, chat and composer" width="49%">
  <img src="docs/images/desktop-orchestrator.png" alt="The desktop app in orchestrator mode with the agents panel" width="49%">
</p>

<sub>The terminal screenshots above are real runs (claude-sonnet-5-5 working on a small demo project, with the
terminal text exactly as the program drew it). The desktop screenshots here are a scripted demo with a fake provider
and canned replies, made to show the layout; the files and test results in them are not real work.</sub>

The composer takes the CLI's slash commands:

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
