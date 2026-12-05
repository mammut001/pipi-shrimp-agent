import type { EngineEvent } from '../../core/types';
import type { CompletionState, CoreEvent, RiskLevel, ToolCallInfo } from './protocol';

export interface CorePermissionRequest {
  requestId: string;
  sessionId: string;
  turnId: string | null;
  tool: ToolCallInfo;
  risk: RiskLevel;
  suggestedScope?: string | null;
}

export interface CoreCompletionUpdate {
  state: CompletionState;
  detail?: string | null;
}

export interface AdapterHooks {
  /** Called synchronously for each permission_request; the caller answers via CoreClient. */
  onPermissionRequest?: (req: CorePermissionRequest) => void;
  onCompletionUpdate?: (update: CoreCompletionUpdate) => void;
  /** TS chat session id to stamp on emitted EngineEvents (defaults to the core session id). */
  sessionId?: string;
}

/**
 * Map one protocol event to zero or more legacy EngineEvents. permission_request
 * and completion_update are routed to hooks; completion_update additionally
 * surfaces as a status_update so existing UIs show it.
 */
export function adaptCoreEvent(event: CoreEvent, hooks: AdapterHooks = {}): EngineEvent[] {
  const stamp = {
    sessionId: hooks.sessionId ?? event.sessionId,
    ...(event.turnId ? { turnId: event.turnId } : {}),
  };
  switch (event.type) {
    case 'text_delta':
      return [{ type: 'text_delta', content: event.content, ...stamp }];
    case 'reasoning_delta':
      return [{ type: 'reasoning_delta', content: event.content, ...stamp }];
    case 'tool_call':
      return [
        {
          type: 'tool_call',
          tool: { id: event.tool.id, name: event.tool.name, arguments: event.tool.arguments },
          ...stamp,
        },
      ];
    case 'tool_result':
      return [
        {
          type: 'tool_result',
          id: event.id,
          content: event.content,
          is_error: event.isError,
          ...stamp,
        },
      ];
    case 'tools_cancelled':
      return [{ type: 'tools_cancelled', tools: event.tools, reason: event.reason, ...stamp }];
    case 'status_update':
      return [{ type: 'status_update', message: event.message, ...stamp }];
    case 'permission_request':
      hooks.onPermissionRequest?.({
        requestId: event.requestId,
        sessionId: event.sessionId,
        turnId: event.turnId,
        tool: event.tool,
        risk: event.risk,
        suggestedScope: event.suggestedScope,
      });
      return [];
    case 'completion_update':
      hooks.onCompletionUpdate?.({ state: event.state, detail: event.detail });
      return [
        {
          type: 'status_update',
          message: `completion: ${event.state}${event.detail ? ` - ${event.detail}` : ''}`,
          ...stamp,
        },
      ];
    case 'turn_complete':
      return [
        {
          type: 'turn_complete',
          ...(event.tokenUsage
            ? {
                tokenUsage: {
                  input_tokens: event.tokenUsage.inputTokens,
                  output_tokens: event.tokenUsage.outputTokens,
                  ...(event.tokenUsage.cacheReadTokens
                    ? { cache_read_tokens: event.tokenUsage.cacheReadTokens }
                    : {}),
                  ...(event.tokenUsage.model ? { model: event.tokenUsage.model } : {}),
                },
              }
            : {}),
          ...stamp,
        },
      ];
    case 'error':
      return [{ type: 'error', error: event.error, ...stamp }];
    default:
      return [];
  }
}
