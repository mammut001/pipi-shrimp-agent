import type { CoreEvent, CoreExitInfo, CoreRequest, CoreWireEvent, RpcErrorBody } from '@/core/protocol';
import type { CoreTransport } from '@/core/Transport';

type Handler = (params: any) => unknown | Promise<unknown>;

/** In-memory transport for unit tests. */
export class FakeTransport implements CoreTransport {
  handlers: Record<string, Handler> = {};
  calls: Array<{ method: string; params: any }> = [];
  startCount = 0;
  stopCount = 0;
  failStarts = 0;
  private eventCbs = new Set<(e: CoreWireEvent) => void>();
  private exitCbs = new Set<(i: CoreExitInfo) => void>();
  private requestCbs = new Set<(r: CoreRequest) => void>();
  /** Responses the client wrote back for core requests. */
  responses: Array<{ id: string | number; outcome: { result: unknown } | { error: RpcErrorBody } }> = [];

  constructor() {
    this.handlers.initialize = () => ({ protocolVersion: 1, coreVersion: 'test', tools: ['bash'] });
    this.handlers['session.create'] = () => ({
      sessionId: 'core-s1',
      session: {
        sessionId: 'core-s1', title: null, createdAt: 1, updatedAt: 1, projectFolder: null, model: null,
      },
    });
    this.handlers['config.set'] = (p) => ({ key: p.key });
    this.handlers['permission.respond'] = () => ({});
    this.handlers['turn.cancel'] = () => ({ cancelled: true });
  }

  async start(): Promise<void> {
    this.startCount += 1;
    if (this.failStarts > 0) {
      this.failStarts -= 1;
      throw new Error('start failed');
    }
  }
  async stop(): Promise<void> {
    this.stopCount += 1;
  }
  async request(method: string, params?: unknown): Promise<unknown> {
    this.calls.push({ method, params });
    const h = this.handlers[method];
    if (!h) throw new Error(`no handler for ${method}`);
    return h(params);
  }
  onEvent(cb: (e: CoreWireEvent) => void): () => void {
    this.eventCbs.add(cb);
    return () => this.eventCbs.delete(cb);
  }
  onExit(cb: (i: CoreExitInfo) => void): () => void {
    this.exitCbs.add(cb);
    return () => this.exitCbs.delete(cb);
  }

  onRequest(cb: (r: CoreRequest) => void): () => void {
    this.requestCbs.add(cb);
    return () => this.requestCbs.delete(cb);
  }
  async respond(id: string | number, outcome: { result: unknown } | { error: RpcErrorBody }): Promise<void> {
    this.responses.push({ id, outcome });
  }
  /** Simulate a core -> client request / notification. */
  coreRequest(r: CoreRequest): void {
    for (const cb of [...this.requestCbs]) cb(r);
  }

  emit(e: CoreWireEvent): void {
    for (const cb of [...this.eventCbs]) cb(e);
  }
  exit(info: CoreExitInfo = { code: 1 }): void {
    for (const cb of [...this.exitCbs]) cb(info);
  }
  callsOf(method: string) {
    return this.calls.filter((c) => c.method === method);
  }
}

export function ev(
  seq: number,
  body: Record<string, unknown>,
  turnId: string | null = 't1',
  sessionId = 'core-s1',
): CoreEvent {
  return { sessionId, turnId, seq, ...body } as CoreEvent;
}

export const tick = () => new Promise<void>((r) => setTimeout(r, 0));

export async function collect<T>(it: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = [];
  for await (const x of it) out.push(x);
  return out;
}
