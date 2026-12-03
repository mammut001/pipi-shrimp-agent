# AutoResearch 经 CLI core 路由:范围与缺口

状态:本地模式迭代轮次**已可路由**(core 开启且在 Tauri 内时走 core,否则 legacy);SSH 模式仍走 legacy
相关:`cli-core-split.md`、`core-protocol.md`(§5.1 `tool.gate`、§5.2 `pathRewrites`)、`../concepts/autoresearch-runtime.md`

## 1. 结论

AutoResearch 唯一的 agent 入口是 `src/services/autoresearch/chatAdapter.ts` 里对
`runHeadlessAgentTurn({ toolExecutionSource: 'autoresearch_phase', ... })` 的调用(每次迭代一轮,
重试/恢复时重复调用)。调度器 `agentRunner.ts` 调用 `shouldRunHeadlessViaCore` ->
`coreIneligibleReason` -> `autoResearchCoreIneligibleReason`(`src/services/core/autoresearchCoreEligibility.ts`)。

此前阻塞路由的三项能力现在都由协议表达(均为加性字段,`PROTOCOL_VERSION` 仍为 1):

| 之前的阻塞项 | 现在 |
|---|---|
| `rewriteToolArguments`(experimentDir -> `iterDir/code`) | 协议 `pathRewrites: [{from,to,except}]`,core 在 gate/权限/执行**之前**按路径分量前缀改写(只做词法改写,`path_security` 仍对改写后的路径生效)。完整 legacy 函数(`.` 绑定、相对文件绑定、`run_experiment.py` 的默认 cwd)仍在 TS 侧 `tool.gate` 处理器里执行,把改写后的 `arguments` 随 allow 回传,因此两条路径的改写完全一致 |
| `allowToolExecution`(有状态 tool-lane 门禁 + 模型可见的 `tool_disabled`) | core -> client 请求 `tool.gate`(turn 设 `toolGate: true`,客户端在 `initialize` 声明 `tool_gate` 能力),deny 作为同形状的 `tool_disabled` JSON 结果回给模型;**fail closed** |
| `get_current_workspace` | core 工具(只读、risk low),返回 session `projectFolder`,JSON 载荷与 legacy 合成工具一致 |

## 2. 现在路由的部分(满足全部条件才走 core)

`toolExecutionSource === 'autoresearch_phase'` 且:

- 若有 `rewriteToolArguments`,则同时带有声明式 `pathRewrites`(chatAdapter 用
  `buildAutoResearchPathRewrites` 生成:`experimentDir -> codeDir`,`except: [experimentDir/runs, iterDir]`);
  只有函数而无声明式规则则保持 legacy;
- `allowedTools` 显式非空,且全部属于 core 暴露的工具(`CORE_EXPOSED_TOOLS`,10 个:
  `read_file`、`list_files`、`path_exists`、`search_files`、`glob_search`、`grep_files`、
  `write_file`、`create_directory`、`execute_command`、`get_current_workspace`);
- `permissionMode === 'bypass'`(映射为 core 的 `allow-all`);有 `workDir`;
- 通用检查(无 `pipiOutputDir`、无工具历史等),`pipishrimp.useCliCore` 未置 0,在 Tauri 内。

`allowToolExecution`(车道门禁)现在**允许**,不再是不合格原因。真实 chatAdapter 的本地迭代
(完整本地目录 + 路径改写 + 车道门禁 + `get_current_workspace`)满足全部条件。

### 与 legacy 保持一致的细节

- 顺序:legacy 是 `rewrite -> onToolCall -> allowToolExecution(看到改写后参数) -> allowedTools 检查 -> 执行`。
  core 下 `tool_call` 事件与 `tool.gate` 请求走不同通道、到达顺序不保证,所以 `coreAgentRunner` 对每个
  call 的 `onToolCall` 钩子做按 id 记忆化:先到者执行钩子,gate 处理器等待它完成,再调用车道门禁。
  钩子拿到的参数总是 legacy 重写函数的输出。
- 车道门禁拒绝 -> `tool.gate` deny -> core 生成
  `{"error":true,"error_kind":"tool_disabled","tool","message":reason,"cause":reason}`
  (`is_error=true`)作为 tool result,模型可见,`onToolResult`/`recordDisabledToolAttempts` 照常识别。
- 不在 `allowedTools` 内的工具:legacy 在门禁之后返回带 "disabled for this AutoResearch run" 文案的
  `tool_disabled`。TS 的 gate 处理器在门禁放行之后做同样检查并 deny(`message` 与 `cause` 文案同 legacy),
  所以门禁的状态变更与文案顺序一致;core 自己的 allowlist 检查只作兜底。
- 流式文本、`onToolCall`/`onToolResult` 钩子、`completion` 合同(验收命令/修复预算)、取消、
  core 崩溃重连失败的报错:有 Jest 覆盖
  (`src/services/core/__tests__/autoresearchCoreRouting.test.ts`、`autoresearchCoreGate.test.ts`)。

### 安全性

- `tool.gate` fail closed:无客户端、客户端未声明 `tool_gate`、断线、超时(默认 30s)、JSON-RPC 错误、
  结果格式错误,全部变成 `tool_disabled` 拒绝结果,工具不执行;turn 在等待 gate 时被取消视为取消而非拒绝
  (客户端收到 `capability.cancel`);迟到的应答被忽略。`toolGate:true` 但客户端未声明能力时,
  `turn.send` 直接 `-32602`。TS 侧同样 fail closed:无已注册处理器、处理器抛错或返回非法值都 deny。
- `pathRewrites` 改写发生在 gate 与权限检查之前,后续检查与引擎的 `path_security` 都看到改写后的路径。
  词法解析 `.`/`..` 后才匹配:`/exp/../etc/x` 不在 `/exp` 之内,保持原样交给 `path_security`;
  `to` 目录下的符号链接由 `path_security` 规范化后拒绝(Rust 测试
  `pipishrimp-runtime/tests/rewrite_security.rs` 在真实引擎工具上覆盖 `..` 与符号链接)。
  命令字符串里的改写只是便利,不是边界,边界仍是 `execute_command` 的命令守卫。
- `pathRewrites` 与 gate 返回的 `arguments` 都只来自发起 turn 的客户端;core 不信任它们到绕过
  `path_security`。

## 3. 仍不路由的部分及原因

| 项 | 为何 |
|---|---|
| SSH 模式工具 `ssh_exec` / `ssh_read_file` / `ssh_upload_file` | **有意保持 legacy。** 这些工具把 `password`/identity 等凭据作为**调用参数**(见 `ssh_bridge.rs`,密码经 `SSHPASS` 环境变量传给子进程),凭据来源在 TS store。放进 core 意味着凭据会写入 core 的会话存储(`SessionStore`)、事件回放缓冲、`tool_call` 事件与协议日志,而 core 没有"按名称脱敏参数"的机制;且 legacy 对 ssh 工具另有 `source==='autoresearch_phase'` 特判(`toolExecutionPolicy.ts`)。要路由须先有显式的凭据通道(例如 core 只收一个不透明的凭据 handle,由客户端侧持有真实凭据)和参数脱敏测试。`EXPOSED_TOOLS` 保持不含 ssh,测试 `rejects ssh tools` 锁定 |
| `requestReflectionDecision`(reflection.ts) | 自带 `invokeRustAPIStream`,不是 headless agent 轮次,不经 runner |
| bootstrap / recipe pinning / 迭代记录 / harness / metrics | TS 侧循环引擎与 store 逻辑,不是 agent 工具调用,不属于 core |

不静默丢弃:凡不满足 §2 的调用,`coreIneligibleReason` 返回带 `autoresearch:` 前缀的明确原因,
调度器回落到 `runHeadlessAgentTurnLegacy`。

## 4. 已知的行为差异(均无害,记录在案)

- core 的 `tool_call` 事件在模型产生调用时发出,携带 core 的前缀改写(`pathRewrites`)结果;`onToolCall`
  钩子收到的是完整 legacy 重写结果(经记忆化钩子计算),与 legacy 一致。stored/模型历史保留模型原始参数
  (legacy 的历史也是原始参数)。
- 车道门禁在 core 下按调用逐个执行(调用前一个工具执行完后才评估下一个),legacy 是整批先评估再执行。
  门禁只依赖车道状态与命令文本,不依赖前一个工具的执行结果,所以不影响判定。
- 本地工具集多了 `get_current_workspace`(所有走 core 的 turn 都可见;只读、无副作用)。

## 5. 未能验证

- 未在真实 Tauri + 内置 CLI sidecar 下运行完整 AutoResearch 迭代(无 GUI/sidecar 环境);Rust 侧用
  tokio duplex 的脚本化客户端、TS 侧用 fake transport 模拟 core 的 gate 往返。`core-request`/`core_respond`
  的 Tauri 桥是通用的(转发任意带 `id`+`method` 的 core 请求),`core_bridge` 测试通过,但 `tool.gate` 的
  端到端(Rust core -> Tauri -> webview -> 回包)未在真机验证。
- `pathRewrites` 的 Windows 路径分支只有单元测试,没有在 Windows 上实跑。
