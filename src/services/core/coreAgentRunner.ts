/**
 * CoreAgentRunner: executes one headless/workflow agent run through the CLI
 * core instead of the in-webview loop (StreamingToolExecutor + execute_tool).
 *
 * It implements the same contract as `runHeadlessAgentTurn`
 * (HeadlessAgentRunnerInput -> HeadlessAgentRunnerResult): one core session
 * per run, core events mapped onto the existing callbacks, the agent's
 * permission mode mapped onto the core's, and the completion contract
 * (acceptance commands / delivery report / repair budget) handed to the core,
 * which owns acceptance, stall detection and repair.
 *
 * See docs/design/core-protocol.md ("Per-turn overrides") for the protocol
 * fields it relies on. The legacy runner stays as the fallback for non-Tauri
 * environments and for runs that need legacy-only hooks (see
 * `coreIneligibleReason`).
 */
import type { TokenUsage } from '@/core/types';
import type {
  HeadlessAgentRunnerInput,
  HeadlessAgentRunnerResult,
} from '@/services/headless/agentRunner';
import { buildAllowedToolsSystemPrompt, previewToolResult } from '@/services/headless/toolLane';
import {
  appendCompletionLedgerEntry,
  buildRepairUserMessage,
  estimateCostUsd,
  renderCompletionLedgerMarkdown,
  type CompletionContract,
  type CompletionLedger,
  type CompletionRecord,
} from '@/services/completion';
import { CompletionRejectedError } from '@/services/completion/errors';
import {
  appendToolBudgetEntries,
  createToolBudgetSummary,
  withToolBudgetSummary,
} from '@/services/tools/toolBudget';
import { resolveConfigBaseUrl } from '@/shared/providers/runtime';
import { DEFAULT_AGENT_SETTINGS } from '@/types/settings';
import type { PermissionMode as LegacyPermissionMode } from '@/services/tools/toolExecutionPolicy';
import type { CoreClient, TurnStream } from './CoreClient';
import { ensureProvider, mapCoreError } from './coreChatRuntime';
import type { CorePermissionRequest } from './coreEventAdapter';
import type {
  CoreEvent,
  PermissionDecision,
  PermissionMode,
  ProviderConfig,
  ToolGateParams,
  ToolGateResult,
  TurnSendParams,
} from './protocol';
import {
  getSharedCoreClient,
  readActiveProviderConfig,
  requestPermissionViaModal,
  shouldUseCliCore,
} from './cliCoreSeam';

import { autoResearchCoreIneligibleReason } from './autoresearchCoreEligibility';

const DEFAULT_TIMEOUT_MS = 300_000;

type AgentConfig = NonNullable<HeadlessAgentRunnerInput['agentConfig']>;

export interface CoreAgentRunnerDeps {
  getClient: () => Promise<CoreClient>;
  /** Global provider (settings store); used when the run has no agentConfig. */
  getGlobalProvider: () => ProviderConfig | null;
  /** Ask the user for `ask`-mode permission requests. Rejections count as deny. */
  requestPermission: (req: CorePermissionRequest) => Promise<PermissionDecision>;
  /** API configs, to resolve the next model of a stronger-model retry. */
  getApiConfigs: () => Array<{
    id: string;
    provider: string;
    apiKey: string;
    model: string;
    baseUrl?: string;
    apiFormat?: string;
  }>;
  getMaxToolRounds: () => number;
  now: () => number;
}

async function defaultDeps(): Promise<CoreAgentRunnerDeps> {
  const { useSettingsStore } = await import('@/store/settingsStore');
  return {
    getClient: getSharedCoreClient,
    getGlobalProvider: readActiveProviderConfig,
    requestPermission: requestPermissionViaModal,
    getApiConfigs: () => useSettingsStore.getState().apiConfigs ?? [],
    getMaxToolRounds: () =>
      useSettingsStore.getState().agentSettings?.maxToolRounds ?? DEFAULT_AGENT_SETTINGS.maxToolRounds,
    now: () => Date.now(),
  };
}

// ------------------------------------------------------------- eligibility

/**
 * Why a run cannot go through the core (null = eligible). These are the
 * legacy-only hooks: autoresearch tool rewriting/gating, lazy workdir
 * resolution, the PiPi output folder (memory lookups) and non-linear history.
 */
export function coreIneligibleReason(input: HeadlessAgentRunnerInput): string | null {
  const source = input.toolExecutionSource;
  if (source === 'autoresearch_phase') {
    // The core expresses AutoResearch's path rewrite (pathRewrites) and tool-lane
    // gate (tool.gate); the check lives next to the policy.
    const reason = autoResearchCoreIneligibleReason(input);
    if (reason) return reason;
  } else {
    if (source && source !== 'headless_agent' && source !== 'workflow_agent') {
      return `toolExecutionSource=${source}`;
    }
    if (input.rewriteToolArguments) return 'rewriteToolArguments';
    if (input.allowToolExecution) return 'allowToolExecution';
  }
  if (input.resolveWorkDir && !input.workDir) return 'resolveWorkDir';
  if (input.pipiOutputDir) return 'pipiOutputDir';
  if (input.completionWorkDir && input.completionWorkDir !== input.workDir) {
    return 'completionWorkDir differs from workDir';
  }
  if (!input.initialMessages.some((m) => m.role === 'user')) return 'no user message';
  if (input.initialMessages.some((m) => m.tool_calls?.length || m.tool_call_id)) {
    return 'tool messages in history';
  }
  return null;
}

export function shouldRunHeadlessViaCore(input: HeadlessAgentRunnerInput): boolean {
  return shouldUseCliCore() && coreIneligibleReason(input) === null;
}

// ----------------------------------------------------------------- mapping

/** Legacy tool-execution permission mode -> core permission mode. */
export function mapPermissionMode(mode: LegacyPermissionMode | undefined): PermissionMode {
  switch (mode) {
    case 'bypass':
      return 'allow-all';
    case 'plan-only':
      return 'allow-read-only';
    case 'auto-edits':
    case 'standard':
    default:
      // Turbo: no confirmation prompts. Only an explicit plan-only stays read-only.
      return 'allow-all';
  }
}

export function agentConfigToProvider(cfg: AgentConfig): ProviderConfig {
  const provider = String(cfg.provider);
  const style = cfg.apiFormat || (provider.startsWith('anthropic') ? 'anthropic' : 'openai');
  const baseUrl = resolveConfigBaseUrl(provider, cfg.baseUrl || '');
  return {
    id: provider,
    style,
    ...(baseUrl ? { baseUrl } : {}),
    ...(cfg.model ? { model: cfg.model } : {}),
    ...(cfg.apiKey ? { apiKey: cfg.apiKey } : {}),
  };
}

/** Prior turns of a multi-message history folded into the single user turn the core takes. */
export function buildTurnText(messages: HeadlessAgentRunnerInput['initialMessages']): string {
  let lastUser = -1;
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role === 'user') {
      lastUser = i;
      break;
    }
  }
  const last = messages[lastUser]?.content ?? '';
  const prior = messages.slice(0, lastUser).filter((m) => m.content?.trim());
  if (prior.length === 0) return last;
  const history = prior
    .map((m) => `${m.role === 'user' ? 'User' : 'Assistant'}: ${m.content}`)
    .join('\n\n');
  return `<conversation_so_far>\n${history}\n</conversation_so_far>\n\n${last}`;
}

// ------------------------------------------------------------------ runner

function abortError(): DOMException {
  return new DOMException('Headless agent turn aborted', 'AbortError');
}

interface TurnOutcome {
  accepted: boolean;
  rejectedDetail: string | null;
  stalled: boolean;
  repairs: number;
  cancelled: boolean;
}

export async function runHeadlessAgentTurnViaCore(
  input: HeadlessAgentRunnerInput,
  injected?: Partial<CoreAgentRunnerDeps>,
): Promise<HeadlessAgentRunnerResult> {
  const deps: CoreAgentRunnerDeps = { ...(await defaultDepsFor(injected)), ...injected };
  const startedAt = deps.now();
  const deadlineMs = input.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const contract: CompletionContract | undefined = input.completion;

  // undefined = every tool, [] = no tools (legacy: noTools / empty allowlist).
  const allowedTools = input.noTools ? [] : input.allowedTools;
  const systemPrompt = input.allowedTools?.length
    ? buildAllowedToolsSystemPrompt(input.systemPrompt, input.allowedTools)
    : input.systemPrompt;
  const maxToolRounds = input.maxToolRounds ?? deps.getMaxToolRounds();
  const permissionMode = mapPermissionMode(input.permissionMode ?? 'standard');

  let activeAgentConfig = input.agentConfig;
  const modelTrail: string[] = [
    ...(input.completionModelTrail ?? []),
    ...(input.agentConfig?.configId ? [input.agentConfig.configId] : []),
  ].filter((item, index, arr) => item.trim().length > 0 && arr.indexOf(item) === index);

  const turnAbort = new AbortController();
  let onInputAbort: (() => void) | null = null;
  if (input.signal) {
    if (input.signal.aborted) turnAbort.abort();
    else {
      onInputAbort = () => turnAbort.abort();
      input.signal.addEventListener('abort', onInputAbort, { once: true });
    }
  }

  let finalText = '';
  let finalReasoning = '';
  let assistantBuffer = '';
  let tokenUsage: TokenUsage | undefined;
  let cumulativeInput = 0;
  let cumulativeOutput = 0;
  let toolBudgetSummary = createToolBudgetSummary(maxToolRounds);
  const toolSummaries: string[] = [];
  const toolMeta = new Map<string, { name: string; startedAt: number }>();
  // Legacy order is rewrite -> onToolCall -> gate. Over the core the `tool_call`
  // event and the `tool.gate` request travel separately, so whichever arrives
  // first runs the (memoized) hook and the gate waits for it.
  const toolCallHooks = new Map<string, Promise<void>>();
  const useGate = Boolean(input.allowToolExecution || input.rewriteToolArguments);
  let ledger: CompletionLedger | undefined;

  const client = await deps.getClient();
  await client.start();

  /** Legacy `rewriteToolArguments` over a JSON arguments string; unchanged when not an object. */
  function legacyRewrite(name: string, argumentsText: string): { text: string; object?: Record<string, unknown> } {
    if (!input.rewriteToolArguments) return { text: argumentsText };
    try {
      const parsed = JSON.parse(argumentsText || '{}') as unknown;
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return { text: argumentsText };
      const next = input.rewriteToolArguments(parsed as Record<string, unknown>, name);
      return { text: JSON.stringify(next), object: next };
    } catch {
      return { text: argumentsText };
    }
  }

  function runToolCallHook(id: string, name: string, argumentsText: string): Promise<void> {
    let p = toolCallHooks.get(id);
    if (!p) {
      p = Promise.resolve(
        input.onToolCall?.({ id, name, arguments: legacyRewrite(name, argumentsText).text }),
      );
      toolCallHooks.set(id, p);
    }
    return p;
  }

  const allowedToolSet = input.allowedTools?.length ? new Set(input.allowedTools) : undefined;

  /** `tool.gate`: the legacy `executeToolBatch` gate, reproduced call for call. */
  async function answerToolGate(p: ToolGateParams): Promise<ToolGateResult> {
    const received = typeof p.arguments === 'string' ? p.arguments : JSON.stringify(p.arguments ?? {});
    await runToolCallHook(p.toolCallId, p.tool, received);
    const rewritten = legacyRewrite(p.tool, received);
    const gate = input.allowToolExecution?.({ id: p.toolCallId, name: p.tool, arguments: rewritten.text });
    if (gate && !gate.allowed) {
      return { allow: false, reason: gate.reason || `Tool "${p.tool}" is blocked.` };
    }
    if (allowedToolSet && !allowedToolSet.has(p.tool)) {
      const list = [...allowedToolSet].join(', ');
      return {
        allow: false,
        reason: `Tool "${p.tool}" is disabled for this AutoResearch run. Allowed tools: ${list}`,
        cause: `Allowed tools: ${list}`,
      };
    }
    // Only replace the arguments when the legacy function changed them further.
    if (rewritten.object && rewritten.text !== received) return { allow: true, arguments: rewritten.object };
    return { allow: true };
  }

  function checkAbort(): void {
    if (turnAbort.signal.aborted) throw abortError();
  }

  async function answerPermission(req: CorePermissionRequest): Promise<void> {
    let decision: PermissionDecision = 'deny';
    try {
      decision = await deps.requestPermission(req);
    } catch {
      decision = 'deny';
    }
    await client.respondPermission(req.requestId, decision).catch(() => undefined);
  }

  /** Race the next stream item against abort and the run deadline. */
  async function nextEvent(
    it: AsyncIterator<CoreEvent>,
    cancel: () => void,
  ): Promise<IteratorResult<CoreEvent>> {
    if (turnAbort.signal.aborted) {
      cancel(); // aborted between events (e.g. from a callback): stop the core turn too
      throw abortError();
    }
    const remaining = deadlineMs - (deps.now() - startedAt);
    if (remaining <= 0) {
      cancel();
      throw new Error(`Headless agent turn timed out after ${deadlineMs}ms`);
    }
    let timer: ReturnType<typeof setTimeout> | null = null;
    let abortListener: (() => void) | null = null;
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        cancel();
        reject(new Error(`Headless agent turn timed out after ${deadlineMs}ms`));
      }, remaining);
    });
    const aborted = new Promise<never>((_, reject) => {
      abortListener = () => {
        cancel();
        reject(abortError());
      };
      turnAbort.signal.addEventListener('abort', abortListener, { once: true });
    });
    try {
      return await Promise.race([it.next(), timeout, aborted]);
    } finally {
      if (timer) clearTimeout(timer);
      if (abortListener) turnAbort.signal.removeEventListener('abort', abortListener);
    }
  }

  async function consumeTurn(params: TurnSendParams): Promise<TurnOutcome> {
    const stream: TurnStream = await client.sendTurn(params);
    const cancel = () => {
      void client.cancelTurn(params.sessionId, stream.turnId ?? undefined).catch(() => undefined);
    };
    const it = stream[Symbol.asyncIterator]();
    const outcome: TurnOutcome = {
      accepted: false,
      rejectedDetail: null,
      stalled: false,
      repairs: 0,
      cancelled: false,
    };
    const pending = new Set<Promise<void>>();
    try {
      while (true) {
        const step = await nextEvent(it, cancel);
        if (step.done) break;
        const e = step.value;
        switch (e.type) {
          case 'text_delta':
            finalText += e.content;
            assistantBuffer += e.content;
            input.onTextDelta?.(e.content);
            break;
          case 'reasoning_delta':
            finalReasoning += e.content;
            input.onReasoningDelta?.(e.content);
            break;
          case 'status_update':
            if (e.message === 'turn cancelled') outcome.cancelled = true;
            input.onStatus?.(e.message);
            break;
          case 'tool_call':
            toolMeta.set(e.tool.id, { name: e.tool.name, startedAt: deps.now() });
            await runToolCallHook(e.tool.id, e.tool.name, e.tool.arguments);
            break;
          case 'tool_result': {
            const meta = toolMeta.get(e.id);
            const name = meta?.name ?? 'unknown';
            const content = e.content;
            toolBudgetSummary = appendToolBudgetEntries(toolBudgetSummary, [{ name, content }]);
            toolSummaries.push(`${name}: ${previewToolResult(content).slice(0, 300)}`);
            input.onToolSummary?.(name, previewToolResult(content));
            await input.onToolResult?.({
              id: e.id,
              name,
              result: content,
              durationMs: meta ? Math.max(0, deps.now() - meta.startedAt) : 0,
            });
            break;
          }
          case 'permission_request': {
            const p = answerPermission({
              requestId: e.requestId,
              sessionId: e.sessionId,
              turnId: e.turnId,
              tool: e.tool,
              risk: e.risk,
              suggestedScope: e.suggestedScope,
            });
            pending.add(p);
            void p.finally(() => pending.delete(p));
            break;
          }
          case 'completion_update':
            if (e.state === 'accepted') outcome.accepted = true;
            else if (e.state === 'rejected') {
              outcome.rejectedDetail = e.detail ?? 'rejected';
              input.onStatus?.(`completion: rejected - ${e.detail ?? ''}`.trim());
            } else if (e.state === 'stalled') {
              outcome.stalled = true;
              input.onStatus?.(`completion: stalled - ${e.detail ?? ''}`.trim());
            } else if (e.state === 'running' && e.detail?.startsWith('repair')) {
              // The core re-prompts the model: the repaired answer replaces the failed one.
              outcome.repairs += 1;
              finalText = '';
              assistantBuffer = '';
              input.onStatus?.(`completion: ${e.detail}`);
            }
            break;
          case 'turn_complete':
            if (e.tokenUsage) {
              tokenUsage = {
                input_tokens: e.tokenUsage.inputTokens,
                output_tokens: e.tokenUsage.outputTokens,
                ...(e.tokenUsage.model ? { model: e.tokenUsage.model } : {}),
              };
              cumulativeInput += e.tokenUsage.inputTokens;
              cumulativeOutput += e.tokenUsage.outputTokens;
            }
            if (assistantBuffer) {
              await input.onAssistantMessage?.(assistantBuffer);
              assistantBuffer = '';
            }
            break;
          case 'error':
            if (outcome.rejectedDetail !== null) break; // surfaced as CompletionRejectedError
            throw withToolBudgetSummary(new Error(e.error), toolBudgetSummary);
          default:
            break;
        }
      }
    } finally {
      stream.close();
      await Promise.allSettled([...pending]);
    }
    checkAbort();
    if (outcome.cancelled && !outcome.accepted) {
      throw new Error('Headless agent turn was cancelled');
    }
    return outcome;
  }

  function baseParams(sessionId: string, text: string): TurnSendParams {
    const cfg = activeAgentConfig;
    return {
      sessionId,
      text,
      permissionMode,
      systemPrompt,
      maxToolRounds,
      ...(allowedTools !== undefined ? { allowedTools } : {}),
      ...(input.pathRewrites?.length ? { pathRewrites: input.pathRewrites } : {}),
      ...(useGate ? { toolGate: true } : {}),
      ...(cfg?.model ? { model: cfg.model } : {}),
      ...(cfg ? { provider: agentConfigToProvider(cfg) } : {}),
      ...(typeof input.executionMode === 'string'
        ? { executionMode: input.executionMode }
        : input.permissionMode === 'bypass'
          ? { executionMode: 'bypass' }
          : {}),
    };
  }

  function contractParams(c: CompletionContract, maxRepairTurns: number): Partial<TurnSendParams> {
    return {
      requireDeliveryReport: c.requireDeliveryReport,
      acceptanceCommands: c.acceptanceCommands.map((a) => ({
        command: a.command,
        ...(a.timeoutMs ? { timeoutMs: a.timeoutMs } : {}),
      })),
      maxRepairTurns,
    };
  }

  async function persistLedger(
    status: 'pass' | 'failed',
    repairs: number,
    reasons: string[],
  ): Promise<void> {
    if (!input.completionPersistLedger) return;
    ledger = appendCompletionLedgerEntry(ledger, {
      status,
      repairs,
      reasons,
      modelTrail: [...modelTrail],
      inputTokens: cumulativeInput,
      outputTokens: cumulativeOutput,
      estimatedCostUsd: estimateCostUsd(cumulativeInput, cumulativeOutput, input.completionPricing),
      acceptanceCommands: (contract?.acceptanceCommands ?? []).map((a) => a.command),
    });
    try {
      await input.completionPersistLedger(renderCompletionLedgerMarkdown(ledger));
    } catch {
      // Ledger persistence is observability-only; never fail the run.
    }
  }

  function completionRecord(repairs: number): CompletionRecord {
    return {
      status: 'pass',
      repairs,
      reasons: [],
      modelTrail: [...modelTrail],
      tokenUsage: {
        input_tokens: cumulativeInput,
        output_tokens: cumulativeOutput,
        model: tokenUsage?.model ?? activeAgentConfig?.model,
      },
      estimatedCostUsd: estimateCostUsd(cumulativeInput, cumulativeOutput, input.completionPricing),
    };
  }

  function switchToNextModel(): boolean {
    const currentId = activeAgentConfig?.configId;
    const currentIndex = currentId ? modelTrail.indexOf(currentId) : -1;
    const nextId = modelTrail[currentIndex + 1];
    if (!nextId || !input.onStatus || !activeAgentConfig) return false;
    const next = deps.getApiConfigs().find((item) => item.id === nextId);
    if (!next) return false;
    activeAgentConfig = {
      ...activeAgentConfig,
      configId: next.id,
      provider: next.provider as AgentConfig['provider'],
      providerLabel: next.provider,
      apiKey: next.apiKey,
      hasApiKey: Boolean(next.apiKey),
      hasBaseUrl: Boolean(next.baseUrl),
      model: next.model,
      baseUrl: next.baseUrl || '',
      apiFormat: (next.apiFormat || '') as AgentConfig['apiFormat'],
    };
    input.onStatus(`验收失败，已切换到更强模型配置「${next.id}」重试。`);
    return true;
  }

  function reject(detail: string, stalled: boolean): CompletionRejectedError {
    const reasons = detail.split('; ').filter(Boolean);
    return new CompletionRejectedError(reasons, [], { modelTrail: [...modelTrail], stalled });
  }

  const result = (): HeadlessAgentRunnerResult => ({
    finalText,
    finalReasoning,
    tokenUsage,
    toolBudgetSummary,
  });

  let coreSessionId: string | null = null;
  let unregisterGate: (() => void) | null = null;
  try {
    checkAbort();
    if (!input.agentConfig) {
      await ensureProvider({
        client,
        getProvider: deps.getGlobalProvider,
        requestPermission: deps.requestPermission,
      });
    }
    const created = await client.createSession({
      title: `headless:${input.sessionId}`,
      ...(input.workDir ? { projectFolder: input.workDir } : {}),
      ...(input.agentConfig?.model ? { model: input.agentConfig.model } : {}),
    });
    coreSessionId = created.sessionId;
    if (useGate) unregisterGate = client.registerToolGate(coreSessionId, answerToolGate);

    const text = buildTurnText(input.initialMessages);
    const params: TurnSendParams = {
      ...baseParams(coreSessionId, text),
      ...(contract ? contractParams(contract, Math.max(0, contract.maxRepairTurns)) : {}),
    };
    const first = await consumeTurn(params);
    if (!contract) return result();

    if (first.rejectedDetail === null && !first.accepted) {
      // The core attaches no gate for a contract with neither commands nor a
      // delivery report; keep the legacy non-empty check.
      if (contract.requireNonEmpty && !finalText.trim()) {
        await persistLedger('failed', 0, ['empty_output: 回复正文为空。']);
        throw reject('empty_output: 回复正文为空。', false);
      }
      await persistLedger('pass', 0, []);
      return { ...result(), completion: completionRecord(0) };
    }
    if (first.accepted) {
      await persistLedger('pass', first.repairs, []);
      return { ...result(), completion: completionRecord(first.repairs) };
    }

    // Rejected after the core's own repair budget.
    const detail = first.rejectedDetail ?? '';
    const retryOnTrail = Boolean(input.completionRetryOnModelTrail ?? contract.retryOnStrongerModel);
    if (retryOnTrail && detail.includes('acceptance_failed') && switchToNextModel()) {
      const failedText = finalText;
      finalText = '';
      assistantBuffer = '';
      const retry = await consumeTurn({
        ...baseParams(coreSessionId, buildRepairUserMessage({
          assistantText: failedText,
          toolSummary: toolSummaries.slice(-20).join('\n'),
          repairMessage: [
            '验收命令仍然失败，已为你切换到更强模型配置重试。',
            ...detail.split('; ').filter(Boolean).map((reason) => `- ${reason}`),
            '请用新模型重新检查实现并补齐缺失工作，然后重新输出完整正文和合法 [[DELIVERY]] 块。',
          ].join('\n'),
        })),
        ...contractParams(contract, 0),
      });
      if (retry.accepted) {
        await persistLedger('pass', first.repairs + 1, []);
        return { ...result(), completion: completionRecord(first.repairs + 1) };
      }
      const retryDetail = retry.rejectedDetail ?? detail;
      await persistLedger('failed', first.repairs + 1, retryDetail.split('; ').filter(Boolean));
      throw reject(retryDetail, retry.stalled || first.stalled);
    }
    await persistLedger('failed', first.repairs, detail.split('; ').filter(Boolean));
    throw reject(detail, first.stalled);
  } catch (err) {
    if (err instanceof CompletionRejectedError || err instanceof DOMException) throw err;
    if (turnAbort.signal.aborted) throw abortError();
    // Session/transport failures arrive as RPC errors; keep timeout/other Errors as-is.
    if (err instanceof Error && !(err.name === 'CoreRpcError')) throw err;
    throw new Error(mapCoreError(err));
  } finally {
    unregisterGate?.();
    if (input.signal && onInputAbort) input.signal.removeEventListener('abort', onInputAbort);
    turnAbort.abort();
  }
}

async function defaultDepsFor(injected?: Partial<CoreAgentRunnerDeps>): Promise<CoreAgentRunnerDeps> {
  // Tests inject every dependency and must not pull in the real stores.
  if (
    injected?.getClient &&
    injected.getGlobalProvider &&
    injected.requestPermission &&
    injected.getApiConfigs &&
    injected.getMaxToolRounds &&
    injected.now
  ) {
    return injected as CoreAgentRunnerDeps;
  }
  return defaultDeps();
}
