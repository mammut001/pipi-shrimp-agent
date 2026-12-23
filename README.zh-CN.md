<div align="center">

[English](README.md) | **简体中文**

# Pipi-Shrimp Agent · 皮皮虾助手

**本地优先的编程 agent：一个 Rust 命令行，外加一个只做显示的桌面窗口。**

Rust · Tokio · Tauri 2 · React/TypeScript · 多模型服务商 · 工具调用 · 多 agent 编排

[官网](https://pipi-shrimp-agent.vercel.app) · [命令行指南](docs/cli-install.md)（英文） · [许可证](LICENSE)

</div>

---

## Relay：把任务交给别的编程 agent

`pipishrimp relay` 在一个临时的 git worktree 里，把你的任务依次交给本机上的其他编程 agent。
每个 agent 做完后运行你给的检查命令，不通过就换下一个接着做。

```bash
pipishrimp agents          # 本机装了哪些 agent
pipishrimp relay "修复 calc.py 里失败的测试" --chain agy,claude --accept "python3 check.py"
git merge relay/<n>        # 检查通过后 relay 会打印这一行
```

不需要配置 API key 或模型服务商：这些 agent 用它们自己的登录。详见
[命令行指南](docs/cli-install.md#handing-a-task-to-those-tools-pipishrimp-relay)（英文）。

## 它是什么

`pipishrimp` 才是产品本体。它是一个终端 agent：读取并修改你的项目、运行命令，做任何有破坏性的操作之前都会先问你。
所有核心逻辑都在 Rust 核心里：模型服务商、工具、会话、权限、上下文文件、插件、编排和价格表。

桌面端是同一个核心（`pipishrimp serve`）的薄客户端：显示同样的会话，问同样的权限问题，运行同样的斜杠命令，
所以行为只在一处定义。

<p align="center">
  <img src="docs/images/cli-orchestrator.png" alt="终端里的 pipishrimp：主 agent 向多个子 agent 分发任务" width="860">
</p>

<p align="center">
  <img src="docs/images/architecture.zh-CN.svg" alt="架构：命令行和桌面端是同一个核心（pipishrimp-core）的两个前端，核心驱动 runtime、engine 和插件" width="860">
</p>

## 能做什么

- **多模型服务商**：Anthropic、OpenAI、Gemini、xAI Grok、DeepSeek、Groq、OpenRouter，以及国内的
  Moonshot / Kimi、智谱 GLM、MiniMax、阶跃星辰 StepFun、阿里通义千问 Qwen、豆包、SiliconFlow，
  还有任意 OpenAI 或 Anthropic 兼容端点，支持流式输出和工具调用。设置界面（"第 n 步 / 共 5 步"）把端点放在 key 之前；
  对于同时有国内站和海外站、账号互不通用的服务商，可以选择 China 或 Global。
- **工作目录**：状态栏显示你当前所在的文件夹；`/cd <文件夹>` 切换到另一个目录，`/cd --new <名字>` 在那里新建项目，
  每个目录有自己的会话、工具工作目录和 `AGENTS.md`。
- **本地工具**：shell、文件、grep/glob、代码执行、MCP 服务器。
- **权限**：询问、自动编辑、全部允许三种模式；破坏性命令一律标出。
- **项目上下文**：像 TUI 一样加载 `AGENTS.md` / `CLAUDE.md`（`pipishrimp context`）。
- **编排模式**：强模型当主 agent，把读代码、写代码交给更便宜的子 agent。`/orchestrate` 会打开一个面板，
  从服务商的实时模型列表里为主 agent、默认子 agent 和每个角色选模型；还可以给子 agent 起自己的名字
  （`tester`、`runner` 等），各自有角色、模型和提示词。终端里能实时看到主节点向各子 agent 分发的节点图，
  按 Enter（或开了 `/mouse on` 后点击）可以查看某个子 agent 正在做什么。
- **目标**：`/goal <条件>` 会一直工作到条件满足（最多 20 轮）。
- **用量和费用**：`/usage` 显示 token 数、来自服务商提示缓存的比例和估算费用，输入、输出、缓存各有颜色，
  缓存占比有一条进度条。价格表内置；`pipishrimp pricing update` 可以刷新。
- **提示缓存**：在 Anthropic 上，工具目录、系统提示和对话前缀都会被缓存，所以长任务或第二个会话重新读取它们时只需很小的费用。
- **无界面运行**：`pipishrimp run "…" --accept "cargo test"` 只有检查通过才以 0 退出。
- **研究循环**：`pipishrimp research` 在 git worktree 里一个接一个地尝试改动，直到指标不再提升。见 `docs/cli-research.md`。
- **插件**：技能和斜杠命令（`pipishrimp plugin`）。见 `docs/cli-plugins.md`。
- **浏览器控制**：`/browse <任务>` 给 agent 一个能读、能点的 Chrome 窗口（Playwright MCP）；
  `/chrome <任务>` 则使用你自己的 Chrome。第一次使用会提示安装插件（也可以运行
  `pipishrimp plugin install browser`）。能读图片的模型也能看到自己截的图。见
  `docs/design/browser-automation.md`。

## 快速开始

### 命令行

Homebrew（macOS 和 Linux）：

```bash
brew tap mammut001/tap
brew trust mammut001/tap   # 新版 Homebrew 默认拒绝未信任的第三方 tap
brew install pipishrimp
pipishrimp                 # 第一次运行会带你完成服务商设置
```

macOS 和 Linux 的预编译压缩包在 [releases 页面](https://github.com/mammut001/pipi-shrimp-agent/releases)
（标签 `cli-v*`）。从源码安装：

```bash
git clone https://github.com/mammut001/pipi-shrimp-agent.git
cd pipi-shrimp-agent
tools/dev-install-cli.sh   # 编译、签名并链接 `pipishrimp`
```

更多内容见[命令行指南](docs/cli-install.md)（英文）：权限模式、会话、目标、用量和费用、relay、编排模式。

### 桌面端

需要：Node.js 18+、pnpm、Rust 工具链，以及 Tauri 的平台依赖。

```bash
pnpm install
pnpm run tauri:dev     # 或：pnpm run tauri:build
```

桌面端使用命令行保存的服务商和模型，所以请先运行一次 `pipishrimp`。开发构建的核心来自 `src-tauri/target/`，
所以运行 `tauri:dev` 之前要先在 `src-tauri` 目录执行 `cargo build -p pipishrimp-cli`（或用 `PIPISHRIMP_BIN` 指定）。
保存的 key 只通过已安装并签名的命令行读取（`tools/dev-install-cli.sh`，或用 `PIPISHRIMP_BIN` 指定），
这样 macOS 只会问一次钥匙串权限，而不是每次重新编译都问。

如果想在普通浏览器里对着真实核心开发界面，见 `tools/dev/README.md`
（`pnpm dev:core` + `pnpm dev`）。

## 桌面端

只有一个窗口：左边是按文件夹分组的会话，中间是对话，开启编排模式后右边是 Agents 面板：
主节点和它的子 agent 画成一张图，每个节点都有实时状态；点击某个子 agent 可以看它正在做什么。

<p align="center">
  <img src="docs/images/desktop-chat.png" alt="桌面端：会话、对话和输入框" width="49%">
  <img src="docs/images/desktop-orchestrator.png" alt="桌面端的编排模式和 Agents 面板" width="49%">
</p>

<sub>上面的终端截图是真实运行（claude-sonnet-5-5 在一个小型演示项目上工作，终端里的文字就是程序实际画出来的）。
这里的桌面端截图是脚本化的演示：用的是带固定回复的假服务商，只为展示界面布局；截图里的文件和测试结果并不是真实工作。</sub>

输入框支持命令行的斜杠命令：

| 命令 | 作用 |
| --- | --- |
| `/new`、`/resume`、`/rename` | 新建、重新打开或重命名会话 |
| `/model [id]` | 查看或切换模型（保存到命令行的配置） |
| `/goal <条件>` | 一直做到条件满足 |
| `/compact` | 总结对话以释放上下文 |
| `/usage` | 本会话的 token 数和估算费用 |
| `/context`、`/plugins`、`/provider` | 与命令行里的同名命令输出一致 |
| `/orchestrate on\|off`、`/agents` | 编排模式和 Agents 面板 |
| `/retry` | 用命令行保存的服务商重新连接 |
| `/browse <任务>` 等 | 已安装插件的斜杠命令，由命令行展开 |

服务商的 key 不会经过界面：请用 `pipishrimp login` 设置。

## 项目结构

```text
src/                       桌面端界面（React + zustand）
├── core/                  CoreClient：通过 JSON-RPC 连接 `pipishrimp serve`，含 Tauri 和开发桥两种传输
├── lib/                   对话记录 reducer、斜杠命令、目标循环、价格、格式化
├── store/                 应用状态和编排状态
└── ui/                    侧边栏、对话、输入框、设置、编排节点图

src-tauri/
├── src/                   桌面外壳：启动核心、转发 JSON-RPC、运行白名单内的命令行命令
└── crates/
    ├── pipishrimp-cli/       `pipishrimp` 可执行文件（TUI、run、research、serve）
    ├── pipishrimp-core/      会话运行时和 stdio 协议服务
    ├── pipishrimp-protocol/  与界面共用的传输类型
    ├── pipishrimp-engine/    模型服务商、工具、MCP、SQLite 持久化
    ├── pipishrimp-runtime/   agent 循环
    └── pipishrimp-plugins/   插件注册表和加载器
```

## 文档

以下文档为英文：

- [安装和使用命令行](docs/cli-install.md)
- [核心协议](docs/design/core-protocol.md)
- [桌面端如何建立在命令行之上](docs/desktop-on-cli.md)
- [编排模式](docs/design/orchestrator-mode.md)

## 许可证

Apache License 2.0。见 [LICENSE](LICENSE)。
