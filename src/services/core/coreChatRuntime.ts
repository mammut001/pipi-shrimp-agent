import type { EngineEvent } from '../../core/types';
import type { CoreClient } from './CoreClient';
import { CoreRpcError } from './Transport';
import { useOrchestratorStore } from '../../store/orchestratorStore';
import { hydrateOrchestrator } from './orchestratorFeed';
import { adaptCoreEvent, type CorePermissionRequest } from './coreEventAdapter';
import {
  ERROR_CODES,
  type OrchestratorConfig,
  type PermissionDecision,
  type PermissionMode,
  type ProviderConfig,
} from './protocol';

export interface CoreChatDeps {
  client: CoreClient;
  /** Active provider (with API key) from the settings store/keychain. Never logged. */
  getProvider: () => ProviderConfig | null;
  /** Ask the user (PermissionModal flow). Rejections are treated as deny. */
  requestPermission: (req: CorePermissionRequest) => Promise<PermissionDecision>;
}

export interface CoreChatTurnInput {
  /** TS chat session id. */
  sessionId: string;
  /** Legacy message history; only the last user message is sent (core owns history). */
  messages?: Array<{ role: string; content: unknown }>;
  /** Overrides `messages` when given. */
  text?: string;
  projectRoot?: string;
  model?: string;
  executionMode?: string;
  permissionMode?: PermissionMode;
  acceptCommands?: string[];
  signal?: AbortSignal;
  /** Orchestrator override for this turn; omit to let the core's persisted config decide. */
  orchestrator?: OrchestratorConfig;
}

interface SessionBinding {
  coreSessionId: string;
  generation: number;
  activeTurnId: string | null;
}

/** TS chat session id -> core session binding (module-level; one core per app). */
const bindings = new Map<string, SessionBinding>();
let appliedProvider: { generation: number; fingerprint: string; client: CoreClient } | null = null;

export function resetCoreChatState(): void {
  bindings.clear();
  appliedProvider = null;
}

export function getCoreSessionId(tsSessionId: string): string | undefined {
  return bindings.get(tsSessionId)?.coreSessionId;
}

/** Cancel the in-flight core turn for a TS session (used by stop-generation). */
export async function cancelCoreChatTurn(client: CoreClient, tsSessionId: string): Promise<void> {
  const b = bindings.get(tsSessionId);
  if (!b) return;
  await client.cancelTurn(b.coreSessionId, b.activeTurnId ?? undefined).catch(() => undefined);
}

function fingerprint(p: ProviderConfig): string {
  return [p.id, p.style, p.baseUrl ?? '', p.model ?? '', p.apiKey ?? ''].join('\u0000');
}

export async function ensureProvider(deps: CoreChatDeps): Promise<void> {
  const provider = deps.getProvider();
  if (!provider) return;
  const fp = fingerprint(provider);
  const gen = deps.client.generation;
  if (
    appliedProvider &&
    appliedProvider.client === deps.client &&
    appliedProvider.generation === gen &&
    appliedProvider.fingerprint === fp
  ) {
    return;
  }
  await deps.client.setProvider(provider);
  appliedProvider = { generation: deps.client.generation, fingerprint: fp, client: deps.client };
}

async function ensureSession(deps: CoreChatDeps, input: CoreChatTurnInput): Promise<SessionBinding> {
  const gen = deps.client.generation;
  const existing = bindings.get(input.sessionId);
  const link = useOrchestratorStore.getState().linkChat;
  if (existing && existing.generation === gen) {
    link(input.sessionId, existing.coreSessionId);
    return existing;
  }
  if (existing) {
    try {
      await deps.client.resumeSession(existing.coreSessionId);
      existing.generation = gen;
      link(input.sessionId, existing.coreSessionId);
      return existing;
    } catch {
      // fall through: core lost the session, create a fresh one
    }
  }
  const created = await deps.client.createSession({
    projectFolder: input.projectRoot,
    model: input.model,
  });
  const binding: SessionBinding = {
    coreSessionId: created.sessionId,
    generation: deps.client.generation,
    activeTurnId: null,
  };
  bindings.set(input.sessionId, binding);
  link(input.sessionId, binding.coreSessionId);
  return binding;
}

export function extractLastUserText(messages: CoreChatTurnInput['messages']): string {
  if (!messages) return '';
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.role !== 'user') continue;
    if (typeof m.content === 'string') return m.content;
    if (Array.isArray(m.content)) {
      return m.content
        .map((part) =>
          typeof part === 'string'
            ? part
            : part && typeof part === 'object' && typeof (part as { text?: unknown }).text === 'string'
              ? (part as { text: string }).text
              : '',
        )
        .filter(Boolean)
        .join('\n');
    }
    return '';
  }
  return '';
}

export function mapCoreError(err: unknown): string {
  if (err instanceof CoreRpcError) {
    if (err.code === ERROR_CODES.SESSION_BUSY) {
      return 'A turn is already running for this session.';
    }
    if (err.code === ERROR_CODES.PROVIDER_NOT_CONFIGURED) {
      return 'No model provider is configured. Run "pipishrimp login" in a terminal (or set the provider in Settings), then try again.';
    }
    if (/speaks protocol/i.test(err.message)) {
      return `The app and the pipishrimp CLI speak different protocol versions (${err.message}). Update the pipishrimp CLI, or unset PIPISHRIMP_BIN if it points at an old build.`;
    }
    if (err.code === ERROR_CODES.INVALID_PARAMS) {
      return `Core rejected the request: ${err.message}`;
    }
    return `Core error (${err.code}): ${err.message}`;
  }
  return err instanceof Error ? err.message : String(err);
}

/**
 * Run one user turn through the CLI core and yield legacy EngineEvents.
 * Errors are yielded as `error` events (never thrown), matching queryLoop.
 */
export async function* runCoreChatTurn(
  deps: CoreChatDeps,
  input: CoreChatTurnInput,
): AsyncGenerator<EngineEvent, void, unknown> {
  const text = input.text ?? extractLastUserText(input.messages);
  let binding: SessionBinding;
  let stream;
  try {
    await deps.client.start();
    await ensureProvider(deps);
    binding = await ensureSession(deps, input);
    stream = await deps.client.sendTurn({
      sessionId: binding.coreSessionId,
      text,
      model: input.model,
      executionMode: input.executionMode,
      permissionMode: input.permissionMode,
      acceptCommands: input.acceptCommands,
      ...(input.orchestrator ? { orchestrator: input.orchestrator } : {}),
    });
  } catch (err) {
    yield { type: 'error', error: mapCoreError(err), sessionId: input.sessionId };
    return;
  }

  binding.activeTurnId = stream.turnId;
  const pendingPermissions = new Set<Promise<void>>();

  const onPermissionRequest = (req: CorePermissionRequest) => {
    const p = (async () => {
      let decision: PermissionDecision = 'deny';
      try {
        decision = await deps.requestPermission(req);
      } catch {
        decision = 'deny';
      }
      await deps.client.respondPermission(req.requestId, decision).catch(() => undefined);
    })();
    pendingPermissions.add(p);
    void p.finally(() => pendingPermissions.delete(p));
  };

  let abortHandler: (() => void) | null = null;
  if (input.signal) {
    abortHandler = () => {
      void deps.client.cancelTurn(binding.coreSessionId, stream.turnId ?? undefined).catch(() => undefined);
    };
    if (input.signal.aborted) abortHandler();
    else input.signal.addEventListener('abort', abortHandler, { once: true });
  }

  try {
    for await (const ev of stream) {
      const out = adaptCoreEvent(ev, { sessionId: input.sessionId, onPermissionRequest });
      for (const e of out) yield e;
    }
    const coreId = binding.coreSessionId;
    const known = useOrchestratorStore.getState().sessions[coreId];
    if (input.orchestrator?.enabled || (known && known.order.length > 0)) {
      void hydrateOrchestrator(deps.client, coreId);
    }
  } finally {
    binding.activeTurnId = null;
    if (abortHandler) input.signal?.removeEventListener('abort', abortHandler);
    stream.close();
  }
}
