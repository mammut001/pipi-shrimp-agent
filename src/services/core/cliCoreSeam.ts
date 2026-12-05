/**
 * Feature flag + app wiring for routing desktop chat turns through the CLI core.
 *
 * Flag `useCliCore` (default ON inside the Tauri desktop app, OFF elsewhere
 * e.g. jest / plain browser where no sidecar exists). Resolution order:
 *   1. env `VITE_USE_CLI_CORE` / `PIPISHRIMP_USE_CLI_CORE` ('1'|'true' on, '0'|'false' off) when `process.env` exists
 *   2. localStorage key `pipishrimp.useCliCore` ('1'/'0') - runtime override for the Tauri webview
 *   3. settings store `agentSettings.useCliCore`
 *
 * Seam (src/core/QueryEngine.ts, runChatTurn, first statement):
 *   if (shouldUseCliCore()) {
 *     return runChatTurnViaCliCore({ sessionId, messages: initialMessages, projectRoot, options, systemPromptSuffix });
 *   }
 */
import type { EngineEvent } from '../../core/types';
import { useSettingsStore } from '../../store/settingsStore';
// This module is imported by the chat, workflow and headless entry points, so it must stay
// light: the heavy parts (CoreClient, the chat runtime, capabilities, the UI store) are loaded
// with dynamic imports only when a turn really goes through the CLI core.
import type { CoreClient } from './CoreClient';
import type { CoreChatDeps } from './coreChatRuntime';
import type { CorePermissionRequest } from './coreEventAdapter';
import type { OrchestratorConfig, PermissionDecision, PermissionMode, ProviderConfig } from './protocol';

export const CLI_CORE_LOCAL_STORAGE_KEY = 'pipishrimp.useCliCore';

function parseFlag(v: string | null | undefined): boolean | undefined {
  if (v == null) return undefined;
  const s = v.trim().toLowerCase();
  if (s === '1' || s === 'true' || s === 'on') return true;
  if (s === '0' || s === 'false' || s === 'off') return false;
  return undefined;
}

export function shouldUseCliCore(): boolean {
  if (typeof process !== 'undefined' && process.env) {
    const fromEnv =
      parseFlag(process.env.VITE_USE_CLI_CORE) ?? parseFlag(process.env.PIPISHRIMP_USE_CLI_CORE);
    if (fromEnv !== undefined) return fromEnv;
  }
  try {
    if (typeof localStorage !== 'undefined') {
      const fromLs = parseFlag(localStorage.getItem(CLI_CORE_LOCAL_STORAGE_KEY));
      if (fromLs !== undefined) return fromLs;
    }
  } catch {
    // storage unavailable
  }
  const fromSettings = useSettingsStore.getState().agentSettings?.useCliCore;
  if (typeof fromSettings === 'boolean') return fromSettings;
  return isTauriRuntime();
}

/** The desktop app is CLI-driven by default; only the Tauri webview has the sidecar bridge. */
function isTauriRuntime(): boolean {
  return (
    typeof window !== 'undefined' &&
    typeof (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ !== 'undefined'
  );
}

let sharedClient: CoreClient | null = null;

export async function getSharedCoreClient(): Promise<CoreClient> {
  if (!sharedClient) {
    const [{ TauriCoreTransport }, { CoreClient: Client }, { createDesktopCapabilityRegistry }] =
      await Promise.all([import('./tauriTransport'), import('./CoreClient'), import('./capabilities')]);
    // Offer the browser tools to the core only where they exist (the Tauri webview).
    const capabilityRegistry = isTauriRuntime() ? createDesktopCapabilityRegistry() : undefined;
    sharedClient = new Client(new TauriCoreTransport(), { client: 'desktop', capabilityRegistry });
    const { attachOrchestratorFeed } = await import('./orchestratorFeed');
    attachOrchestratorFeed(sharedClient);
  }
  return sharedClient;
}

/** Active provider from the settings store (key stays in memory, never logged). */
export function readActiveProviderConfig(): ProviderConfig | null {
  const cfg = useSettingsStore.getState().getActiveConfig();
  if (!cfg) return null;
  const style = cfg.apiFormat || (cfg.provider.startsWith('anthropic') ? 'anthropic' : 'openai');
  return {
    id: cfg.provider,
    style,
    ...(cfg.baseUrl ? { baseUrl: cfg.baseUrl } : {}),
    ...(cfg.model ? { model: cfg.model } : {}),
    ...(cfg.apiKey ? { apiKey: cfg.apiKey } : {}),
  };
}

export async function requestPermissionViaModal(req: CorePermissionRequest): Promise<PermissionDecision> {
  let commandPreview: string | null = null;
  try {
    const parsed = JSON.parse(req.tool.arguments) as Record<string, unknown>;
    if (typeof parsed.command === 'string') commandPreview = parsed.command;
  } catch {
    // arguments not JSON
  }
  const { useUIStore } = await import('../../store/uiStore');
  const approved = await useUIStore.getState().waitForPermission({
    id: req.requestId,
    name: req.tool.name,
    arguments: req.tool.arguments,
    description: `Approve execution for ${req.tool.name}? (risk: ${req.risk})`,
    source: 'assistant_tool_call',
    commandPreview,
    riskReason: `risk: ${req.risk}`,
    sessionId: req.sessionId,
  });
  return approved ? 'allow_once' : 'deny';
}

export interface ChatTurnViaCoreArgs {
  sessionId: string;
  messages: Array<{ role: string; content: unknown }>;
  projectRoot?: string;
  /** Desktop persona / output folder / goal text appended to the core's system prompt. */
  systemPromptSuffix?: string;
  options?: { signal?: AbortSignal; allowedTools?: string[]; noTools?: boolean };
}

export async function* runChatTurnViaCliCore(
  args: ChatTurnViaCoreArgs,
): AsyncGenerator<EngineEvent, void, unknown> {
  const client = await getSharedCoreClient();
  const { runCoreChatTurn } = await import('./coreChatRuntime');
  const deps: CoreChatDeps = {
    client,
    getProvider: readActiveProviderConfig,
    requestPermission: requestPermissionViaModal,
  };
  // Ask mode sets noTools: the core refuses every call. Plan mode passes an
  // allowedTools allowlist: restrict to read-only tools. Danger sends neither,
  // so the core default (allow-all, destructive calls still confirmed) applies.
  const permissionMode: PermissionMode | undefined = args.options?.noTools
    ? 'deny'
    : args.options?.allowedTools?.length
      ? 'allow-read-only'
      : undefined;
  const { useOrchestratorStore, buildOrchestratorOverride } = await import('../../store/orchestratorStore');
  const { mode } = useOrchestratorStore.getState();
  let persisted: Partial<OrchestratorConfig> | null = null;
  if (mode === 'on') {
    try {
      const v = (await client.getConfig('orchestrator')).value;
      if (v && typeof v === 'object') persisted = v as Partial<OrchestratorConfig>;
    } catch {
      // no persisted config readable: fall back to the core defaults
    }
  }
  const orchestrator = buildOrchestratorOverride(mode, '', persisted) // the persisted config is the one source of model choices;
  yield* runCoreChatTurn(deps, {
    sessionId: args.sessionId,
    messages: args.messages,
    projectRoot: args.projectRoot,
    systemPromptSuffix: args.systemPromptSuffix,
    signal: args.options?.signal,
    permissionMode,
    orchestrator,
  });
}

/** For stop-generation paths that want to cancel the core turn directly. */
export async function cancelChatTurnViaCliCore(sessionId: string): Promise<void> {
  if (!sharedClient) return;
  const { cancelCoreChatTurn } = await import('./coreChatRuntime');
  await cancelCoreChatTurn(sharedClient, sessionId);
}
