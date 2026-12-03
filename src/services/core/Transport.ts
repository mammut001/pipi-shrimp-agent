import type { CoreExitInfo, CoreRequest, CoreWireEvent, RpcErrorBody } from './protocol';

/**
 * Pure transport to the CLI core. The Tauri implementation lives in
 * tauriTransport.ts; unit tests use a fake. `request` rejects with
 * CoreRpcError (JSON-RPC error) or any other Error (transport failure).
 */
export interface CoreTransport {
  start(): Promise<void>;
  request(method: string, params?: unknown): Promise<unknown>;
  stop(): Promise<void>;
  onEvent(cb: (event: CoreWireEvent) => void): () => void;
  onExit(cb: (info: CoreExitInfo) => void): () => void;
  /** Requests/notifications FROM the core (capability.invoke / capability.cancel). Optional. */
  onRequest?(cb: (req: CoreRequest) => void): () => void;
  /** Answer a core request received via onRequest (exactly one of result / error). */
  respond?(id: string | number, outcome: { result: unknown } | { error: RpcErrorBody }): Promise<void>;
}

export class CoreRpcError extends Error {
  readonly code: number;
  readonly data?: unknown;
  constructor(body: RpcErrorBody) {
    super(body.message);
    this.name = 'CoreRpcError';
    this.code = body.code;
    this.data = body.data;
  }
}

/** Normalise whatever a transport rejected with into CoreRpcError when it is a JSON-RPC error. */
export function toRpcError(err: unknown): Error {
  if (err instanceof Error) return err;
  let candidate: unknown = err;
  if (typeof err === 'string') {
    try {
      candidate = JSON.parse(err);
    } catch {
      return new Error(err);
    }
  }
  if (
    candidate &&
    typeof candidate === 'object' &&
    typeof (candidate as RpcErrorBody).code === 'number' &&
    typeof (candidate as RpcErrorBody).message === 'string'
  ) {
    return new CoreRpcError(candidate as RpcErrorBody);
  }
  return new Error(typeof err === 'string' ? err : JSON.stringify(err));
}
