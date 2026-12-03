/**
 * CoreSwarmAgentRunner: runs ONE swarm member through the CLI core (one core
 * session per member run) instead of the in-webview single streaming call.
 *
 * What stays in the webview (swarm owns it):
 * - lifecycle / task / run bookkeeping and the task_result hand-off to the
 *   leader (done by the caller, `runAgentBackground`),
 * - the inbox (repository + messageService + inboxCoordinator polling),
 * - the permission bridge (leader/host approval + audit trail),
 * - transcript capture.
 *
 * What the core owns: the LLM loop, tool execution, permission prompts.
 *
 * Inbox semantics: messages addressed to the member that arrive while it is
 * running are captured from the repository event bus (the coordinator's
 * poller may mark them read first, so we do not depend on read state). When a
 * turn ends and actionable messages (task_assignment / answer / question) are
 * waiting, they are delivered as a follow-up turn on the SAME core session
 * (bounded by `maxFollowUpTurns`), so the member keeps its context.
 *
 * Fallback: `dispatchSwarmMemberRun` uses the legacy runner outside Tauri,
 * when `pipishrimp.useCliCore=0`, or when the core could not be started.
 */
import type { CoreClient, TurnStream } from './CoreClient';
import { ensureProvider, mapCoreError } from './coreChatRuntime';
import type { CorePermissionRequest } from './coreEventAdapter';
import type { CoreEvent, PermissionDecision, PermissionMode, ProviderConfig, TurnSendParams } from './protocol';
import { getSharedCoreClient, readActiveProviderConfig, shouldUseCliCore } from './cliCoreSeam';
import * as repo from '@/services/swarm/repository';
import { registerMemberRun } from '@/services/swarm/memberRuns';
import { markRead } from '@/services/swarm/messageService';
import {
  recordAssistantOutput,
  recordToolCall,
  recordToolResult,
  recordTranscript,
} from '@/services/swarm/transcript';
import type { SwarmMessage } from '@/services/swarm/types';

const DEFAULT_TIMEOUT_MS = 300_000;
const DEFAULT_MAX_FOLLOW_UPS = 3;
const DEFAULT_MAX_TOOL_ROUNDS = 25;
const ACTIONABLE: ReadonlySet<string> = new Set(['task_assignment', 'answer', 'question']);

export interface SwarmMemberRunInput {
  /** Swarm runtime agent id (repository key). */
  agentId: string;
  /** Chat session that owns the swarm run (tags permission modals). */
  sessionId: string;
  prompt: string;
  systemPrompt: string;
  workDir?: string;
  model?: string;
  provider?: ProviderConfig;
  permissionMode?: PermissionMode;
  /** Absent = all core tools, [] = none. */
  allowedTools?: string[];
  maxToolRounds?: number;
  timeoutMs?: number;
  maxFollowUpTurns?: number;
  signal?: AbortSignal;
}

export interface SwarmMemberRunResult {
  content: string;
  success: boolean;
  error?: string;
  cancelled?: boolean;
  /** Core could not be started: nothing ran, the caller may fall back to legacy. */
  coreUnavailable?: boolean;
  turns: number;
}

export interface CoreSwarmDeps {
  getClient: () => Promise<CoreClient>;
  getGlobalProvider: () => ProviderConfig | null;
  /** Route a core permission request to the leader/host (default: swarm permission bridge). */
  requestPermission: (
    req: CorePermissionRequest,
    ctx: { agentId: string; sessionId: string },
  ) => Promise<PermissionDecision>;
  now: () => number;
}

async function bridgePermission(
  req: CorePermissionRequest,
  ctx: { agentId: string; sessionId: string },
): Promise<PermissionDecision> {
  const agent = repo.getAgent(ctx.agentId);
  if (!agent) return 'deny';
  const { enqueuePermissionInUI } = await import('@/services/swarm/permissionBridge');
  const approved = await enqueuePermissionInUI({
    sessionId: ctx.sessionId,
    teamId: agent.teamId,
    agentId: agent.id,
    agentName: agent.name,
    taskId: agent.currentTaskId,
    toolName: req.tool.name,
    toolArgs: req.tool.arguments,
  });
  return approved ? 'allow_once' : 'deny';
}

const defaultDeps: CoreSwarmDeps = {
  getClient: getSharedCoreClient,
  getGlobalProvider: readActiveProviderConfig,
  requestPermission: bridgePermission,
  now: () => Date.now(),
};

function abortError(): DOMException {
  return new DOMException('Swarm member run aborted', 'AbortError');
}

export function formatInboundMessages(msgs: SwarmMessage[]): string {
  return msgs
    .map((m) => {
      const from = repo.getAgent(m.fromAgentId)?.name ?? m.fromAgentId;
      return `[Message from ${from} (${m.messageType})]\n${m.content}`;
    })
    .join('\n\n');
}

export async function runSwarmMemberViaCore(
  input: SwarmMemberRunInput,
  injected?: Partial<CoreSwarmDeps>,
): Promise<SwarmMemberRunResult> {
  const deps: CoreSwarmDeps = { ...defaultDeps, ...injected };
  const startedAt = deps.now();
  const deadlineMs = input.timeoutMs ?? DEFAULT_TIMEOUT_MS;
  const maxFollowUps = input.maxFollowUpTurns ?? DEFAULT_MAX_FOLLOW_UPS;
  const agentId = input.agentId;
  const taskId = repo.getAgent(agentId)?.currentTaskId;

  const abort = new AbortController();
  const unregister = registerMemberRun(agentId, abort);
  const onInputAbort = () => abort.abort();
  if (input.signal) {
    if (input.signal.aborted) abort.abort();
    else input.signal.addEventListener('abort', onInputAbort, { once: true });
  }

  // Capture inbound messages for the whole run (see header).
  const inbound: SwarmMessage[] = [];
  const seen = new Set<string>(repo.getMessagesForAgent(agentId).map((m) => m.id));
  const unsubscribe = repo.subscribe((e) => {
    if (e.type !== 'message:created' || seen.has(e.entityId)) return;
    const m = repo.getMessage(e.entityId);
    if (m && m.toAgentId === agentId) {
      seen.add(m.id);
      inbound.push(m);
    }
  });

  const cleanup = () => {
    unsubscribe();
    unregister();
    input.signal?.removeEventListener('abort', onInputAbort);
  };

  let client: CoreClient;
  try {
    client = await deps.getClient();
    await client.start();
  } catch (err) {
    cleanup();
    return { content: '', success: false, error: mapCoreError(err), coreUnavailable: true, turns: 0 };
  }

  const toolNames = new Map<string, string>();
  let coreSessionId: string | null = null;
  let turns = 0;
  let finalText = '';

  async function answerPermission(req: CorePermissionRequest): Promise<void> {
    let decision: PermissionDecision = 'deny';
    try {
      decision = await deps.requestPermission(req, { agentId, sessionId: input.sessionId });
    } catch {
      decision = 'deny';
    }
    await client.respondPermission(req.requestId, decision).catch(() => undefined);
  }

  async function nextEvent(
    it: AsyncIterator<CoreEvent>,
    cancel: () => void,
  ): Promise<IteratorResult<CoreEvent>> {
    if (abort.signal.aborted) {
      cancel();
      throw abortError();
    }
    const remaining = deadlineMs - (deps.now() - startedAt);
    if (remaining <= 0) {
      cancel();
      throw new Error(`Swarm member run timed out after ${deadlineMs}ms`);
    }
    let timer: ReturnType<typeof setTimeout> | null = null;
    let listener: (() => void) | null = null;
    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        cancel();
        reject(new Error(`Swarm member run timed out after ${deadlineMs}ms`));
      }, remaining);
    });
    const aborted = new Promise<never>((_, reject) => {
      listener = () => {
        cancel();
        reject(abortError());
      };
      abort.signal.addEventListener('abort', listener, { once: true });
    });
    try {
      return await Promise.race([it.next(), timeout, aborted]);
    } finally {
      if (timer) clearTimeout(timer);
      if (listener) abort.signal.removeEventListener('abort', listener);
    }
  }

  async function consumeTurn(text: string): Promise<string> {
    const params: TurnSendParams = {
      sessionId: coreSessionId!,
      text,
      permissionMode: input.permissionMode ?? 'allow-all',
      systemPrompt: input.systemPrompt,
      maxToolRounds: input.maxToolRounds ?? DEFAULT_MAX_TOOL_ROUNDS,
      ...(input.allowedTools !== undefined ? { allowedTools: input.allowedTools } : {}),
      ...(input.model ? { model: input.model } : {}),
      ...(input.provider ? { provider: input.provider } : {}),
    };
    const stream: TurnStream = await client.sendTurn(params);
    turns += 1;
    const cancel = () => {
      void client.cancelTurn(params.sessionId, stream.turnId ?? undefined).catch(() => undefined);
    };
    const it = stream[Symbol.asyncIterator]();
    const pending = new Set<Promise<void>>();
    let turnText = '';
    let cancelled = false;
    try {
      while (true) {
        const step = await nextEvent(it, cancel);
        if (step.done) break;
        const e = step.value;
        switch (e.type) {
          case 'text_delta':
            turnText += e.content;
            break;
          case 'status_update':
            if (e.message === 'turn cancelled') cancelled = true;
            break;
          case 'tool_call':
            toolNames.set(e.tool.id, e.tool.name);
            recordToolCall(agentId, e.tool.name, e.tool.arguments);
            break;
          case 'tool_result':
            recordToolResult(agentId, toolNames.get(e.id) ?? 'unknown', e.content);
            break;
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
          case 'error':
            throw new Error(e.error);
          default:
            break;
        }
      }
    } finally {
      stream.close();
      await Promise.allSettled([...pending]);
    }
    if (abort.signal.aborted || cancelled) throw abortError();
    return turnText;
  }

  try {
    if (abort.signal.aborted) throw abortError();
    if (!input.provider) {
      await ensureProvider({
        client,
        getProvider: deps.getGlobalProvider,
        requestPermission: async () => 'deny',
      });
    }
    const created = await client.createSession({
      title: `swarm:${agentId}`,
      ...(input.workDir ? { projectFolder: input.workDir } : {}),
      ...(input.model ? { model: input.model } : {}),
    });
    coreSessionId = created.sessionId;

    let text = input.prompt;
    for (let followUp = 0; ; followUp++) {
      finalText = await consumeTurn(text);
      const batch = inbound.splice(0);
      const actionable = batch.some((m) => ACTIONABLE.has(m.messageType));
      if (!actionable || followUp >= maxFollowUps) break;
      if (finalText) recordAssistantOutput(agentId, finalText);
      for (const m of batch) {
        markRead(m.id);
        recordTranscript(agentId, {
          role: 'user',
          content: `Inbox ${m.messageType} from ${repo.getAgent(m.fromAgentId)?.name ?? m.fromAgentId}: ${m.content.slice(0, 300)}`,
          eventType: 'user_prompt_injected',
          taskId,
        });
      }
      text = formatInboundMessages(batch);
    }
    return { content: finalText, success: true, turns };
  } catch (err) {
    if ((err instanceof DOMException && err.name === 'AbortError') || abort.signal.aborted) {
      return { content: finalText, success: false, error: 'cancelled', cancelled: true, turns };
    }
    const msg = err instanceof Error && err.name !== 'CoreRpcError' ? err.message : mapCoreError(err);
    return { content: finalText, success: false, error: msg, turns };
  } finally {
    cleanup();
  }
}

export function shouldRunSwarmMemberViaCore(): boolean {
  return shouldUseCliCore();
}

/**
 * Dispatcher: core when enabled and available, otherwise the legacy runner.
 * `legacy` is only invoked if the core did not start (nothing was executed),
 * so a member never runs twice.
 */
export async function dispatchSwarmMemberRun<T>(
  input: SwarmMemberRunInput,
  legacy: () => Promise<T>,
  toLegacyShape: (r: SwarmMemberRunResult) => T,
  injected?: Partial<CoreSwarmDeps> & { enabled?: () => boolean },
): Promise<T> {
  const enabled = injected?.enabled ?? shouldRunSwarmMemberViaCore;
  if (!enabled()) return legacy();
  const res = await runSwarmMemberViaCore(input, injected);
  if (res.coreUnavailable) return legacy();
  return toLegacyShape(res);
}
