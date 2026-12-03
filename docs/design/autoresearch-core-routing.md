# AutoResearch 经 CLI core 路由:范围与缺口

状态:部分落地(eligibility 显式化 + 测试;真实迭代轮次**仍走 legacy**)
相关:`cli-core-split.md`、`core-protocol.md`、`../concepts/autoresearch-runtime.md`

## 1. 结论

AutoResearch 唯一的 agent 入口是 `src/services/autoresearch/chatAdapter.ts` 里对
`runHeadlessAgentTurn({ toolExecutionSource: 'autoresearch_phase', ... })` 的调用(每次迭代一轮,
重试/恢复时重复调用)。该调用带三项 core 目前无法表达的东西,所以**真实迭代今天全部保持 legacy**,
这是有意为之,不是遗漏。

调度器 `agentRunner.ts` 无需修改:它调用 `shouldRunHeadlessViaCore`,后者调用
`coreIneligibleReason`。本次改动只让 `coreIneligibleReason` 对 `autoresearch_phase`
改用显式的 `autoResearchCoreIneligibleReason`(`src/services/core/autoresearchCoreEligibility.ts`),
而不是对该来源一刀切拒绝。

## 2. 路由的部分(满足全部条件才走 core)

`toolExecutionSource === 'autoresearch_phase'` 且:

- 无 `rewriteToolArguments`、无 `allowToolExecution`;
- `allowedTools` 显式非空,且全部属于 core 暴露的工具
  (`read_file`、`list_files`、`path_exists`、`search_files`、`glob_search`、`grep_files`、
  `write_file`、`create_directory`、`execute_command`);
- `permissionMode === 'bypass'`(自主运行,映射为 core 的 `allow-all`);
- 有 `workDir`(作为 core session 的 `projectFolder`);
- 以及通用检查(无 `pipiOutputDir`、无工具历史等),并且 `pipishrimp.useCliCore` 未置 0、在 Tauri 内。

满足时与 workflow/headless 路径一致:流式文本、`onToolCall`/`onToolResult` 钩子(事后观察型,
AutoResearch 的事件/转录/迭代记录钩子可用)、`completion` 合同(验收命令/修复预算由 core 负责)、
取消、core 崩溃重连失败的报错,均有 Jest 覆盖(`src/services/core/__tests__/autoresearchCoreRouting.test.ts`)。

当前 chatAdapter **没有任何调用满足这些条件**(见 §3),所以这是为后续放开预留的、经过测试的子集,
而非已生效的行为变化。

## 3. 不路由的部分及原因

| 项 | 来源 | 为何不能进 core |
|---|---|---|
| `rewriteToolArguments`(`experimentPathRewrite.ts`) | chatAdapter,存在 `currentRunDir.codeDir` 时(常态) | 把 experimentDir 绝对路径映射到迭代 `iterDir/code`。core 逐字执行参数,没有逐调用改写钩子。不改写则 agent 会改到原目录,破坏迭代快照隔离 |
| `allowToolExecution`(`chatAdapterToolHooks.ts`) | chatAdapter,总是提供 | 有状态的 tool-lane 门禁(阶段顺序、`tool_disabled` JSON 结果被模型和 `recordDisabledToolAttempts` 使用)。core 的 allowedTools 是静态集合,无法按阶段/顺序否决,也无法返回自定义的模型可见拒绝内容 |
| `get_current_workspace` | 本地 catalog 第一项 | TS 合成工具,Rust ToolExecutor 未暴露;allowedTools 含它即判定不合格 |
| SSH 模式工具 `ssh_exec` / `ssh_read_file` / `ssh_upload_file` | `buildAutoResearchToolCatalog` ssh 分支 | 不在 `EXPOSED_TOOLS`;且 legacy 对 ssh 工具有 `source==='autoresearch_phase'` 的特判(`toolExecutionPolicy.ts`) |
| `requestReflectionDecision`(reflection.ts) | 自带 `invokeRustAPIStream`,不是 headless agent | 非 agent 轮次,不经 runner,本次不动 |
| bootstrap / recipe pinning / 迭代记录 / harness / metrics | `autoresearch/bootstrap/**`、`autoresearchStore*`、`loopEngine.*` | 这些是 TS 侧循环引擎与 store 逻辑,不是 agent 工具调用;不暴露给模型,也不属于 core。无需路由,保持 TS |

不静默丢弃:凡含上述任一项的调用,`coreIneligibleReason` 返回带 `autoresearch:` 前缀的明确原因,
调度器回落到 `runHeadlessAgentTurnLegacy`。

## 4. 放开真实迭代所需的 core/协议能力(不在本任务范围内,需 src-tauri 侧)

1. **逐调用工具改写**:协议字段如 `pathRewrites: [{from, to}]`(或 `toolArgRewrite` 规则),
   由 core 在执行前改写 `path/cwd/file_path/...`,等价 `rewriteAutoResearchToolArguments`。
2. **工具门禁/阶段 lane**:协议字段如 `toolLanes`(按序的 phase -> 允许工具、允许的转移),
   或让 core 对每次调用向客户端发 `tool_gate_request` 并等待 allow/deny+reason(与 permission_request 类似,
   但对所有工具触发)。拒绝结果需回写为 `tool_disabled` JSON。
3. **`get_current_workspace`**:在 ToolExecutor 暴露(返回 session projectFolder),或用 system prompt 注入替代。
4. **SSH 工具**:将 `ssh_exec`/`ssh_read_file`/`ssh_upload_file` 加入 `EXPOSED_TOOLS` 并附风险等级,
   以及 SSH 凭据来源(目前在 TS store)。
5. 另可选:用 `permission_request`(ask 模式)实现门禁不可行——只读工具不触发请求,且拒绝文案不是 `tool_disabled`。

满足 1-3 后,本地模式迭代即可路由:只需在 `autoResearchCoreIneligibleReason` 里放行并传入新字段;
`CORE_EXPOSED_TOOLS` 需与 `pipishrimp-runtime/src/tools.rs` 的 `EXPOSED_TOOLS` 同步(测试已锁定本地 catalog 覆盖)。

## 5. 未能验证

- 未在真实 Tauri + 内置 CLI sidecar 下运行完整 AutoResearch 迭代(无 GUI/sidecar 环境);仅 fake transport 的单测。
- `src/services/headless/__tests__/agentRunner.test.ts` 的 "times out ... after 50ms" 用例有计时抖动
  (收到 49ms),与本改动无关(legacy 路径)。
