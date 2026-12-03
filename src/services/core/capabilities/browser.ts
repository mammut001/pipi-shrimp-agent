/**
 * `browser` capability: lets the Rust core drive the desktop's browser tools
 * (embedded webview / chromiumoxide / page-agent) via `capability.invoke`.
 *
 * Nothing is reimplemented here: calls go through the existing
 * StreamingToolExecutor, so the desktop's own hooks still apply (Chrome
 * connection prompt, backend policy preview, argument sanitising).
 *
 * Permission: the core has already gated the call with its PermissionGate
 * (user prompt / policy) before sending `capability.invoke`, so the desktop
 * does not prompt a second time (`permissionMode: 'bypass'`). The executor is
 * pinned to BROWSER_TOOL_NAMES via `allowedTools`, so this path can never run
 * a non-browser tool even if the core asked for one.
 */
import { BROWSER_TOOL_NAMES } from '../../browser/browserTools';
import {
  CAPABILITY_BROWSER,
  ERROR_CODES,
  type CapabilityInvokeParams,
  type CapabilityInvokeResult,
} from '../protocol';
import { CapabilityError, type CapabilityHandler } from './registry';

/** The slice of StreamingToolExecutor this capability needs (injectable for tests). */
export interface BrowserToolExecutor {
  executeBatch(
    requests: Array<{ id: string; name: string; arguments: Record<string, any> }>,
    options: {
      sessionId: string;
      source?: any;
      permissionMode?: any;
      allowedTools?: string[];
      browserIntent?: boolean;
    },
  ): Promise<{ results: Array<{ id: string; content: string; is_error: boolean }> }>;
}

export interface BrowserCapabilityOptions {
  /** Defaults to the app-wide StreamingToolExecutor (loaded lazily). */
  executor?: BrowserToolExecutor;
}

async function defaultExecutor(): Promise<BrowserToolExecutor> {
  const mod = await import('../../StreamingToolExecutor');
  return mod.defaultToolExecutor as unknown as BrowserToolExecutor;
}

export function createBrowserCapability(options: BrowserCapabilityOptions = {}): CapabilityHandler {
  return {
    capability: CAPABILITY_BROWSER,
    tools: BROWSER_TOOL_NAMES,
    async invoke(
      params: CapabilityInvokeParams,
      signal: AbortSignal,
    ): Promise<CapabilityInvokeResult> {
      if (signal.aborted) return { content: 'cancelled', isError: true };
      const executor = options.executor ?? (await defaultExecutor());
      const run = executor
        .executeBatch(
          [{ id: params.requestId, name: params.tool, arguments: params.arguments }],
          {
            sessionId: params.sessionId,
            source: 'assistant_tool_call',
            permissionMode: 'bypass',
            allowedTools: [...BROWSER_TOOL_NAMES],
            browserIntent: true,
          },
        )
        .then((batch): CapabilityInvokeResult => {
          const r = batch.results.find((x) => x.id === params.requestId) ?? batch.results[0];
          if (!r) {
            throw new CapabilityError(
              `browser tool '${params.tool}' returned no result`,
              ERROR_CODES.INTERNAL_ERROR,
            );
          }
          return { content: r.content, isError: !!r.is_error };
        });
      // The executor cannot be interrupted mid-action: on cancel we stop
      // waiting (the core has already abandoned the call) and let the browser
      // action finish in the background.
      const aborted = new Promise<CapabilityInvokeResult>((resolve) => {
        signal.addEventListener('abort', () => resolve({ content: 'cancelled', isError: true }), {
          once: true,
        });
      });
      run.catch(() => undefined); // avoid an unhandled rejection if we lose the race
      return Promise.race([run, aborted]);
    },
  };
}
