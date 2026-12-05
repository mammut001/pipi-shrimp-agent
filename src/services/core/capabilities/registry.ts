import {
  ERROR_CODES,
  type CapabilityInvokeParams,
  type CapabilityInvokeResult,
  type RpcErrorBody,
} from '../protocol';

/** A capability the desktop client provides to the core (e.g. `browser`). */
export interface CapabilityHandler {
  /** Name advertised in `initialize.capabilities`. */
  readonly capability: string;
  /** Tools this handler may run; anything else is rejected before `invoke`. */
  readonly tools: readonly string[];
  /** Run one tool. `signal` aborts on `capability.cancel` / core exit. */
  invoke(params: CapabilityInvokeParams, signal: AbortSignal): Promise<CapabilityInvokeResult>;
}

export class CapabilityError extends Error {
  constructor(
    message: string,
    readonly code: number = ERROR_CODES.INTERNAL_ERROR,
  ) {
    super(message);
    this.name = 'CapabilityError';
  }
  toRpcError(): RpcErrorBody {
    return { code: this.code, message: this.message };
  }
}

/** Dispatches `capability.invoke` to registered handlers and tracks cancellation. */
export class CapabilityRegistry {
  private readonly handlers = new Map<string, CapabilityHandler>();
  private readonly inflight = new Map<string, AbortController>();

  register(handler: CapabilityHandler): this {
    this.handlers.set(handler.capability, handler);
    return this;
  }

  /** Capability names to advertise in `initialize`. */
  capabilities(): string[] {
    return [...this.handlers.keys()];
  }

  async invoke(params: CapabilityInvokeParams): Promise<CapabilityInvokeResult> {
    const handler = this.handlers.get(params.capability);
    if (!handler) {
      throw new CapabilityError(
        `capability '${params.capability}' is not provided by this client`,
        ERROR_CODES.CAPABILITY_UNAVAILABLE,
      );
    }
    // The core only offers tools it knows, but never trust the wire: a handler
    // runs only the tools it declared.
    if (!handler.tools.includes(params.tool)) {
      throw new CapabilityError(
        `tool '${params.tool}' is not part of capability '${params.capability}'`,
        ERROR_CODES.CAPABILITY_UNAVAILABLE,
      );
    }
    const controller = new AbortController();
    this.inflight.set(params.requestId, controller);
    try {
      return await handler.invoke(params, controller.signal);
    } finally {
      this.inflight.delete(params.requestId);
    }
  }

  /** `capability.cancel`: abort one in-flight call. Returns whether it was known. */
  cancel(requestId: string): boolean {
    const c = this.inflight.get(requestId);
    if (!c) return false;
    c.abort();
    return true;
  }

  /** Core exited / client stopped: abort everything. */
  cancelAll(): void {
    for (const c of this.inflight.values()) c.abort();
  }
}

export function isInvokeParams(v: unknown): v is CapabilityInvokeParams {
  if (!v || typeof v !== 'object') return false;
  const p = v as Record<string, unknown>;
  return (
    typeof p.capability === 'string' &&
    typeof p.tool === 'string' &&
    typeof p.requestId === 'string' &&
    typeof p.sessionId === 'string' &&
    typeof p.turnId === 'string' &&
    !!p.arguments &&
    typeof p.arguments === 'object' &&
    !Array.isArray(p.arguments)
  );
}
