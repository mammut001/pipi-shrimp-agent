# 设计文档:抽出独立 CLI(agent core),桌面前端降级为客户端

状态:已实施(见下方「实施状态」);本文其余部分保留设计时的推理
日期:2026-12-03

## 实施状态(2026-12-04)

| 阶段 | 内容 | 状态 |
|---|---|---|
| 0 | 协议与边界 | 完成(JSON-RPC/NDJSON,golden 测试,`protocolVersion`) |
| 1–2 | 能力外置 / 核心去 Tauri | 完成(`pipishrimp-engine` 与 `pipishrimp-core` 不依赖 Tauri) |
| 3 | `pipishrimp run` 与 `serve` | 完成 |
| 4 | TUI | 完成(onboarding、斜杠命令补全、orchestrator 面板、会话管理) |
| 5 | 桌面前端改为协议客户端 | 基本完成:聊天、workflow、headless agent、浏览器能力默认走 core;桌面使用 CLI 保存的 provider(`config export`);尚缺真机端到端验收 |
| 6 | 迁到 Rust core | 完成(core 直接用 Rust 实现,方案 B) |

方向上的后续取舍(与最初设计不同):沙箱已删除,改为"删除类调用每次确认";Swarm、TS 自动编排、TS AutoResearch 已删除,
委派统一为 core 的 Orchestrator,研究循环为命令行 `pipishrimp research`;Workflow 保留。
桌面 webview 可调用面也一并收窄:移除 fs、shell 插件及其权限,注销 27 个前端从未调用的 Tauri 命令(含任意 URL 的 `proxy_http_request`、`run_agent`、`open_devtools`),删除遗留的 TS 子代理运行器 `commands/agent.rs`。

## 1. 目标与非目标

**目标**
- 提供一个独立可执行的 `pipi` CLI(形态类似 agy / grok / Claude Code),能在终端交互使用,也能 headless 运行(`pipi run`),并能被 CI 或其他 agent 调用。
- agent 的"大脑"(会话运行时、工具调度、权限、完成度判定、持久化)归 CLI/daemon 所有。
- Tauri 桌面前端变成这个 core 的一个客户端:只负责展示和输入,不再直接持有 agent 逻辑。
- 解耦后前后端可独立迭代。

**非目标(本期不做)**
- 不重写 workflow / swarm / orchestration 等重编排层,第一阶段它们保持原样。
- 不做远程多机部署和鉴权(协议预留,但不实现)。
- 不改变现有用户数据格式。

## 2. 现状盘点(基于当前代码)

### 2.1 分层
| 层 | 位置 | 内容 |
|---|---|---|
| Rust 工具/基础设施 | `src-tauri/src` | `tools/`(process_manager、ssh_bridge、execution_policy、registry)、`claude/` + `providers/`(LLM 流式)、`database/`(sessions、projects、swarm、token_usage)、`mcp/`、`browser/`;约 230 处 command 注册 |
| TS agent 运行时 | `src/core` | `runtime/SessionRuntime`(706 行)、`runtime/queryLoop`(739 行)、`ToolResultChannel`、`streamAdapter` |
| TS 编排 | `src/services` | `headless/agentRunner`(903 行)、`workflowEngine`、`orchestration`、`swarm`、`completion`、`StreamingToolExecutor` |
| UI + 状态 | `src/components`、`src/store` | React + zustand(store 约 1 万行,业务状态与 UI 状态混合) |

### 2.2 好消息:核心已经有宿主抽象
- `EngineEvent`(`src/core/types.ts`)被明确定义为**可 JSON 序列化的传输类型**:`text_delta`、`reasoning_delta`、`tool_call_request`、`tool_batch_request`、`tool_result`、`tools_cancelled`、`turn_complete`、`error` 等。工具结果通过 `SessionHandle` 按 `requestId` 回传。这几乎就是事件协议的雏形。
- `RuntimeHost`(`src/core/runtime/RuntimeHost.ts`)已注释说明"让 SessionRuntime 不依赖 Tauri/IPC,可在桌面、headless、单测中运行"。
- `src/services/headless/agentRunner.ts` 已经是无 UI 跑 agent 的雏形(含 completion 账本、stall 检测、验收命令)。

### 2.3 Tauri 耦合的实际接缝(比想象窄)
运行时核心对 Tauri 的真实依赖集中在少数几处:
1. **LLM 流式**:`src/core/streamAdapter.ts` → `invoke('send_claude_sdk_chat_streaming')` + 监听 `claude-token` / `claude-reasoning` / `claude-tool-use` 事件。
2. **工具执行**:`src/services/streamingToolExecutorNative.ts` → `invoke('execute_tool')` / `execute_tool_batch`。
3. **子进程取消**:`tauriRuntimeHost.ts` → `invoke('stop_subprocess')`。
4. **压缩调用**:`src/services/api/compactLLM.ts`。
5. **周边**:`headless/systemPrompt.ts` 等处的 `invoke`、对 `useSettingsStore` / `useUIStore` 等 zustand store 的直接读取。

全仓库共有 157 个文件引用 `@tauri-apps`(含大量 UI 与测试),但**核心循环只有上面这几个接缝**。

### 2.4 真正的阻碍
- headless runner 与运行时仍直接读 zustand store(设置、UI 状态)。
- 权限确认是 UI 交互(`PermissionModal`、`swarm/permissionBridge`、`permissionLedger`)。
- 会话与项目持久化在 Rust SQLite 中,CLI 必须与桌面端共享同一份数据。
- 浏览器 / 截图 / Typst 等工具依赖 webview 或桌面环境。

## 3. 总体架构

```
                        ┌───────────────────────────────┐
                        │        pipi-core (agent)      │
                        │ SessionRuntime / queryLoop    │
                        │ 工具调度 / 权限 / completion  │
                        │ 会话持久化 / 事件流           │
                        └──────────────┬────────────────┘
                                       │  Core Protocol (JSON-RPC 2.0 + 事件流)
              ┌────────────────────────┼─────────────────────────┐
              │                        │                         │
        pipi (TUI 交互)          pipi run --json            Tauri 桌面前端
                                  (CI / 其他 agent)         (纯展示/输入)
```

- **形态**:一个二进制 `pipi`,多个子命令:
  - `pipi`:交互式 TUI。
  - `pipi run "<任务>" [--json] [--accept "<命令>"]`:headless,一次性运行,退出码反映验收结果。
  - `pipi serve`:daemon 模式,监听 stdio 或本地 Unix socket,供桌面前端等客户端连接。
- **进程模型**:桌面端启动时拉起(或连接)`pipi serve`,所有 agent 操作通过协议完成。TUI 和 headless 模式可以内嵌 core,也可以连已有 daemon。

## 4. 关键决策:core 用什么语言实现

| | 方案 A:TS core(Bun 编译)+ Rust 工具 sidecar | 方案 B:Rust 原生 core |
|---|---|---|
| 复用 | 直接复用 `src/core`、`headless`、`completion`、`workflowEngine` | 需重写这些模块,几千到上万行 TS |
| 工作量 | 中:主要是替换 5 个接缝、拆 store | 大 |
| 分发 | `bun build --compile` 生成单文件二进制;另需 Rust sidecar | 单二进制,最简单 |
| 性能/启动 | 够用,启动略慢于 Rust | 最优 |
| 风险 | Rust ↔ TS 多一层 IPC;两套语言长期并存 | 迁移期长,期间两套 core 并存 |

**建议:先走 A,协议先行,保留迁到 B 的退路。**
理由:核心已具备宿主抽象,接缝窄,A 能在较短时间产出可用 CLI,并验证协议设计。协议稳定后,可以逐个模块(先 `queryLoop` + `SessionRuntime`)迁到 Rust,前端和 CLI 客户端不受影响,因为它们只依赖协议。

> 说明:这与此前口头建议(倾向 Rust)有出入。读完 `core/runtime` 后,发现它已基本 Tauri-free,所以先 A 后 B 的性价比更高。若你更看重"单二进制、长期纯 Rust",可以直接选 B,代价是首个可用版本更晚。

## 5. 能力提供方(Capability Provider)模型

core 不直接假设自己有 UI 或 webview。所有"可能不存在"的能力抽象成 provider,在握手时声明:

| 能力 | 默认提供方 | 说明 |
|---|---|---|
| `llm.stream` | Rust sidecar(复用 `claude/`、`providers/`) | 流式推理 |
| `tool.exec`(shell、fs、search) | Rust sidecar(复用 `tools/registry`) | 含 `execution_policy`、`path_security` |
| `storage` | Rust sidecar(复用 `database/`) | 与桌面端共享 SQLite |
| `mcp` | Rust sidecar(复用 `mcp/`) | |
| `permission.prompt` | **客户端提供**(TUI / 桌面前端 / 策略自动模式) | 见 §7 |
| `browser`、`screenshot`、`typst` | **仅桌面客户端提供**,CLI 下缺省 | 缺失时工具从可用列表中剔除,而非运行时报错 |

方案 A 中,Rust sidecar 复用现有 `src-tauri` 代码,新增 `[[bin]]`(例如 `pipi-tools`),通过 stdio JSON-RPC 暴露上述能力。需要把 `commands/` 中依赖 `tauri::State`、`AppHandle` 的部分与纯逻辑分离(见 §9 阶段 1)。

## 6. Core Protocol(事件协议草案)

传输:JSON-RPC 2.0,换行分隔(NDJSON),运行于 stdio 或本地 Unix socket。每条消息带 `protocolVersion`(握手时协商)。

### 6.1 客户端 → core(请求)
| 方法 | 说明 |
|---|---|
| `initialize` | 握手:协议版本、客户端类型、客户端提供的 capability 列表 |
| `session.create` / `session.resume` / `session.list` | 会话管理 |
| `turn.send` | 发送用户消息,启动一轮,参数含模型、执行模式、工作目录、验收命令等 |
| `turn.cancel` | 取消进行中的轮次 |
| `permission.respond` | 回复权限请求 |
| `config.get` / `config.set` | 设置读写 |
| `run.start`(headless) | 带 `CompletionContract` 的一次性运行 |

### 6.2 core → 客户端(通知,流式)
直接沿用并稳定现有 `EngineEvent` 语义,统一加上 `sessionId` / `turnId` / 单调递增的 `seq`:

- `text_delta`、`reasoning_delta`
- `tool_call`、`tool_result`、`tools_cancelled`
- `status_update`
- `permission_request`(**新增**,见 §7)
- `completion_update`(**新增**,承载 completion 账本、验收结果、stall 提示)
- `turn_complete`(含 token 用量)、`error`

### 6.3 要求
- 所有 payload 保持 JSON 可序列化(`EngineEvent` 现有约束)。
- 事件带 `seq`,客户端断线重连后可按 `seq` 补发,需要在 core 侧留出最近事件缓冲(或落盘到会话)。
- 协议用 JSON Schema(或 Rust/TS 共享类型生成)作为单一事实来源,并在 CI 校验两侧一致(类似现有 `tools/check-tauri-commands.mjs` 的做法)。

## 7. 权限模型

当前权限确认是 UI 行为。拆分后:

- core 产生 `permission_request { requestId, tool, args, risk, suggestedScope }`,**阻塞**对应工具调用,等待 `permission.respond`。
- 各客户端实现:
  - TUI:终端内询问(y / n / always for this session)。
  - 桌面前端:沿用 `PermissionModal`。
  - headless:按策略自动决定,参数 `--permission-mode`(例如 `deny`、`allow-read-only`、`allow-all`),与现有 `execution_policy` / `PermissionMode` 对齐。
- `permissionLedger`(已批准的范围记录)移入 core,保证各客户端行为一致。
- 默认安全:headless 在没有显式策略时拒绝高风险工具。

## 8. 状态与持久化

- **以 core 为准**:会话、消息、权限账本、completion 账本、token 用量由 core 写入同一个 SQLite(沿用 `database/`,保持 schema 兼容)。
- 桌面前端的 zustand store 只保留 UI 状态(面板开关、选中项、草稿);业务状态改为订阅 core 事件并本地缓存。
- 配置:CLI 与桌面端共享同一份设置文件;敏感信息继续走系统 keyring(现有 `secure_storage`),CLI 同样读取。
- 并发:同一个数据库可能被桌面端和 CLI 同时使用,需要明确:同一 `sessionId` 同时只允许一个 owner(core 内持锁,另一方只读观察)。

## 9. 分阶段迁移计划

每个阶段都应可独立合并、桌面端行为不变。

### 阶段 0:协议与边界(约 1 周)
- 定稿 §6 协议,产出 JSON Schema 与 TS/Rust 类型生成。
- 梳理并列出 core 依赖的全部 Tauri 接缝(§2.3),建立"core 禁止 import `@tauri-apps`"的 lint 规则(可扩展 `check-repo-hygiene`)。
- 验收:协议文档评审通过;lint 规则能在 CI 中报出当前违规点。

### 阶段 1:Rust 能力外置为 sidecar(约 2 周)
- 把 `claude/` + `providers/`、`tools/registry`、`database/`、`mcp/` 中与 Tauri 运行时无关的逻辑,抽到可被 bin 和 Tauri app 共用的 crate(建议拆成 cargo workspace:`pipi-engine`、`pipi-tools`,Tauri app 依赖它们)。
- 新增 `pipi-tools` bin,通过 stdio JSON-RPC 暴露 `llm.stream`、`tool.exec`、`storage`、`mcp`。
- Tauri 的 command 变成对共享 crate 的薄封装,避免两套逻辑。
- 验收:不启动 Tauri,命令行即可调用 `llm.stream` 与 `tool.exec`;桌面端回归测试全绿。

### 阶段 2:TS core 去 Tauri 化(约 2 周)
- 在 `src/core` 与 `headless` 引入 `Transport` 接口,替换 §2.3 的 5 个接缝;提供两个实现:`TauriTransport`(现状)与 `StdioTransport`(连 sidecar)。
- 把运行时对 `useSettingsStore` / `useUIStore` 的读取,改为通过显式传入的 `RuntimeConfig`。
- 验收:`SessionRuntime` + `queryLoop` 在纯 Node/Bun 环境下通过现有 runtime 单测与 soak 测试。

### 阶段 3:`pipi run` 与 `pipi serve`(约 2 周)
- 用 Bun 编译出 `pipi`;实现 `run`(基于现有 `headless/agentRunner` + `completion`)与 `serve`(协议服务端)。
- 实现 headless 权限策略与退出码约定(验收失败非 0)。
- 验收:`pipi run "…" --accept "pnpm test"` 能端到端完成一个真实任务;输出 `--json` 事件流可被脚本消费。

### 阶段 4:TUI(约 2 周)
- 终端交互界面:流式输出、工具调用折叠展示、权限提示、会话恢复。
- 验收:日常对话和工具调用可在终端完成,会话与桌面端互通。

### 阶段 5:桌面前端改为协议客户端(约 3-4 周,可渐进)
- 桌面端启动 `pipi serve`,新增 `CoreClient`;逐个功能把直连 `invoke` + store 业务逻辑替换为协议调用(先聊天主流程,再 workflow 页面)。
- 拆分 zustand store 中的业务状态与 UI 状态。
- 验收:关闭 Tauri 内的 agent 直连路径后,聊天与 workflow 主流程回归通过。

### 阶段 6(可选):逐步迁到 Rust core(方案 B)
- 按 `queryLoop` → `SessionRuntime` → `completion` → 重编排的顺序,逐模块迁移;每迁一个模块,都用同一套协议一致性测试保证行为不变。

## 10. 测试与验证策略
- **协议一致性测试**:同一组录制的事件序列,在 TS core 和(未来)Rust core 上回放,输出必须一致。
- **复用现有资产**:`src/core/runtime/soak`、`docs/soak-runner.md` 的 soak 流程、`completion` 的单测,迁移后继续作为回归基线。
- **三客户端冒烟**:TUI、`pipi run`、桌面端各跑一遍同一个任务,对比最终产物与账本。
- **CI**:新增 "core 无 Tauri 依赖" lint、协议 schema 一致性检查、`pipi run` 冒烟用例。

## 11. 风险与待决问题

| 风险 / 问题 | 缓解 / 待决 |
|---|---|
| Rust ↔ TS 双语言长期并存,维护成本高 | 协议先行;阶段 6 作为收敛路径,是否执行视阶段 3-5 后的实际痛点决定 |
| 抽 crate 时发现 `commands/` 与 `tauri::State` 深度耦合 | 阶段 1 先做耦合清单和估时,必要时缩小 sidecar 首批暴露的能力 |
| 桌面端与 CLI 同时写同一 SQLite | 会话级 owner 锁;SQLite 使用 WAL;并发场景写入测试 |
| 浏览器 / 截图等工具在 CLI 下不可用 | 能力握手 + 从工具列表剔除;长期可考虑 CLI 内置 headless Chromium(现有 `chromiumoxide`) |
| 协议设计失误后改动代价大 | 阶段 0 重点评审;`protocolVersion` 协商;先内部使用再对外承诺稳定 |
| `workflowEngine` / `swarm` 与 zustand store 耦合更深 | 阶段 3 之前不动;先让它们作为"TS 侧客户端"继续运行,再评估下沉 |

**已确认的决策(2026-12-03)**
1. core 用 **Rust** 实现(不再走 TS core 过渡方案)。TS 运行时仅作为行为参照,逐模块移植。
2. 优先交付 **TUI 与 headless**(`pipishrimp run`)。
3. 桌面端**必须由 CLI 驱动**:最终通过 `pipishrimp serve` 连接,不保留直连路径。
4. 分发:**Homebrew**,CLI 名称 **`pipishrimp`**。

## 12. 落地结构(Rust workspace)

workspace 根在 `src-tauri/Cargo.toml`(保持 `src-tauri/target` 不变,不影响现有打包脚本),成员位于 `src-tauri/crates/`:

| crate | 职责 |
|---|---|
| `pipishrimp-protocol` | §6 的协议类型(JSON-RPC、`Event`、各 params),已落地 |
| `pipishrimp-engine` | 从 `src-tauri/src` 抽出的、与 Tauri 无关的基础设施:providers、database、mcp、tools、claude 流式、models、pricing 等;Tauri app 通过 re-export 使用 |
| `pipishrimp-core` | agent 运行时:会话循环(对应 `queryLoop`/`SessionRuntime`)、工具调度、权限、completion、协议服务端 |
| `pipishrimp-cli` | 二进制 `pipishrimp`:`run` / `serve` / TUI(ratatui) |

### 阶段 5 进展:agent 执行走 core

`runHeadlessAgentTurn`(`src/services/headless/agentRunner.ts`)现为分发器:Tauri 内(CLI core 开启)走 `src/services/core/coreAgentRunner.ts`(`CoreAgentRunner`,每次运行一个 core session,验收/重试预算/stall 由 core 负责),否则或遇到仅 legacy 支持的钩子(autoresearch 的 `toolExecutionSource`/`rewriteToolArguments`/`allowToolExecution`、`resolveWorkDir`、`pipiOutputDir`、tool 历史消息)回退到 `runHeadlessAgentTurnLegacy`。workflow 引擎经由该分发器,开启 core 时不再回退到直连 `send_claude_sdk_chat_streaming`。协议增量见 core-protocol.md「Per-turn overrides」。
