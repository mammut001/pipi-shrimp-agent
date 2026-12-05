import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { CoreExitInfo, CoreRequest, CoreWireEvent, RpcErrorBody } from './protocol';
import { toRpcError, type CoreTransport } from './Transport';

/** Tauri bridge: commands core_start/core_request/core_stop, events core-event/core-exit/core-request (answered via core_respond). */
export class TauriCoreTransport implements CoreTransport {
  async start(): Promise<void> {
    await invoke('core_start');
  }

  async request(method: string, params?: unknown): Promise<unknown> {
    try {
      return await invoke('core_request', { method, params: params ?? null });
    } catch (err) {
      throw toRpcError(err);
    }
  }

  async stop(): Promise<void> {
    await invoke('core_stop');
  }

  onEvent(cb: (event: CoreWireEvent) => void): () => void {
    return this.subscribe<CoreWireEvent>('core-event', cb);
  }

  onExit(cb: (info: CoreExitInfo) => void): () => void {
    return this.subscribe<CoreExitInfo>('core-exit', cb);
  }

  onRequest(cb: (req: CoreRequest) => void): () => void {
    return this.subscribe<CoreRequest>('core-request', cb);
  }

  async respond(
    id: string | number,
    outcome: { result: unknown } | { error: RpcErrorBody },
  ): Promise<void> {
    await invoke('core_respond', {
      id,
      result: 'result' in outcome ? outcome.result : null,
      error: 'error' in outcome ? outcome.error : null,
    });
  }

  private subscribe<T>(name: string, cb: (payload: T) => void): () => void {
    let unlisten: UnlistenFn | null = null;
    let cancelled = false;
    void listen<T>(name, (e) => cb(e.payload)).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }
}
