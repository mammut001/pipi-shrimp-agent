import {
  ERROR_CODES,
  MIN_PROTOCOL_VERSION,
  PROTOCOL_VERSION,
  isTerminalEvent,
  type AgentSummary,
  type ClientKind,
  type ConfigGetResult,
  type CoreEvent,
  type CoreExitInfo,
  type CoreRequest,
  type CoreMethod,
  type CoreWireEvent,
  type EventsReplayResult,
  type InitializeResult,
  type MethodMap,
  type ModelsListResult,
  type PermissionDecision,
  type ProviderConfig,
  type SessionCreateParams,
  type SessionCreateResult,
  type SessionListResult,
  type SessionResumeResult,
  type HistoryMessage,
  type SessionCompactResult,
  type TurnCancelResult,
  type TurnSendParams,
} from './protocol';
import { toRpcError, type CoreTransport } from './Transport';

export interface CoreClientOptions {
  client?: ClientKind;
  capabilities?: string[];
  /** Reconnect attempts after core-exit before giving up (default 3). */
  maxReconnectAttempts?: number;
  /** Delay between reconnect attempts in ms (default 250). */
  reconnectDelayMs?: number;
}

/** Async-iterable stream of the events of one turn. Ends after the terminal event. */
export class TurnStream implements AsyncIterable<CoreEvent> {
  turnId: string | null = null;
  private queue: CoreEvent[] = [];
  private waiters: Array<(r: IteratorResult<CoreEvent>) => void> = [];
  private finished = false;

  constructor(
    readonly sessionId: string,
    private readonly onClose: () => void,
  ) {}

  /** @internal */
  push(event: CoreEvent): void {
    if (this.finished) return;
    const waiter = this.waiters.shift();
    if (waiter) waiter({ value: event, done: false });
    else this.queue.push(event);
  }

  /** @internal */
  end(): void {
    if (this.finished) return;
    this.finished = true;
    for (const w of this.waiters.splice(0)) w({ value: undefined, done: true });
  }

  /** Stop consuming; the core turn is not cancelled (use CoreClient.cancelTurn). */
  close(): void {
    this.end();
    this.onClose();
  }

  [Symbol.asyncIterator](): AsyncIterator<CoreEvent> {
    return {
      next: () => {
        const item = this.queue.shift();
        if (item) return Promise.resolve({ value: item, done: false });
        if (this.finished) return Promise.resolve({ value: undefined, done: true });
        return new Promise((resolve) => this.waiters.push(resolve));
      },
      return: () => {
        this.close();
        return Promise.resolve({ value: undefined, done: true });
      },
    };
  }
}

interface Collector {
  sessionId: string;
  turnId: string | null;
  buffer: CoreEvent[];
  stream: TurnStream;
}

export class CoreClient {
  private readonly clientKind: ClientKind;
  private readonly capabilities: string[];
  private readonly maxReconnectAttempts: number;
  private readonly reconnectDelayMs: number;

  private ready: Promise<InitializeResult> | null = null;
  private initResult: InitializeResult | null = null;
  private generationCount = 0;
  private reconnecting: Promise<void> | null = null;
  private stopping = false;
  private readonly lastSeq = new Map<string, number>();
  private readonly activeWorkers = new Map<string, { agentSessionId: string; parentSessionId: string }>();
  /** sessionId -> turn seen running; a turn the core started itself has no collector. */
  private readonly openTurns = new Map<string, string>();
  private readonly collectors = new Set<Collector>();
  private readonly listeners = new Set<(e: CoreEvent) => void>();
  private readonly unsubs: Array<() => void> = [];

  constructor(
    private readonly transport: CoreTransport,
    options: CoreClientOptions = {},
  ) {
    this.clientKind = options.client ?? 'desktop';
    this.capabilities = options.capabilities ?? ['permission.prompt'];
    this.maxReconnectAttempts = options.maxReconnectAttempts ?? 3;
    this.reconnectDelayMs = options.reconnectDelayMs ?? 250;
    this.unsubs.push(
      transport.onEvent((e) => this.handleWireEvent(e)),
      transport.onExit((info) => this.handleExit(info)),
    );
    if (transport.onRequest) {
      // This client offers no capabilities, so any core -> client request is answered "not found".
      this.unsubs.push(
        transport.onRequest((req) => {
          if (req.id === undefined || req.id === null) return;
          void transport
            .respond?.(req.id, {
              error: { code: ERROR_CODES.METHOD_NOT_FOUND, message: `method not found: ${req.method}` },
            })
            .catch(() => undefined);
        }),
      );
    }
  }

  // ---- lifecycle ----

  /** Start the core (if needed) and run the initialize handshake. Idempotent. */
  start(): Promise<InitializeResult> {
    this.stopping = false;
    if (!this.ready) {
      this.ready = this.startAndInitialize().catch((err) => {
        this.ready = null;
        throw err;
      });
    }
    return this.ready;
  }

  async stop(): Promise<void> {
    this.stopping = true;
    this.ready = null;
    for (const c of [...this.collectors]) this.failCollector(c, 'core client stopped');
    this.activeWorkers.clear();
    this.openTurns.clear();
    await this.transport.stop();
  }

  dispose(): void {
    for (const u of this.unsubs.splice(0)) u();
  }

  /** Increments on every successful (re)initialize; lets callers re-apply per-process config. */
  get generation(): number {
    return this.generationCount;
  }

  get coreInfo(): InitializeResult | null {
    return this.initResult;
  }

  private async startAndInitialize(): Promise<InitializeResult> {
    await this.transport.start();
    const result = (await this.rawRequest('initialize', {
      protocolVersion: PROTOCOL_VERSION,
      minProtocolVersion: MIN_PROTOCOL_VERSION,
      client: this.clientKind,
      capabilities: this.capabilities,
    })) as InitializeResult;
    this.initResult = result;
    this.generationCount += 1;
    return result;
  }

  // ---- requests ----

  private async rawRequest<M extends CoreMethod>(
    method: M,
    params: MethodMap[M][0],
  ): Promise<MethodMap[M][1]> {
    try {
      return (await this.transport.request(method, params)) as MethodMap[M][1];
    } catch (err) {
      throw toRpcError(err);
    }
  }

  /** Typed request; waits for start/reconnect first. */
  async request<M extends CoreMethod>(
    method: M,
    params: MethodMap[M][0],
  ): Promise<MethodMap[M][1]> {
    if (method !== 'initialize') {
      if (this.reconnecting) await this.reconnecting;
      await this.start();
    }
    return this.rawRequest(method, params);
  }

  createSession(params?: SessionCreateParams): Promise<SessionCreateResult> {
    return this.request('session.create', params);
  }
  resumeSession(sessionId: string): Promise<SessionResumeResult> {
    return this.request('session.resume', { sessionId });
  }
  listSessions(): Promise<SessionListResult> {
    return this.request('session.list', {});
  }
  listAgents(sessionId: string): Promise<{ agents: AgentSummary[] }> {
    return this.request('agent.list', { sessionId });
  }
  cancelAgent(agentId: string): Promise<{ cancelled: boolean }> {
    return this.request('agent.cancel', { agentId });
  }
  cancelTurn(sessionId: string, turnId?: string): Promise<TurnCancelResult> {
    return this.request('turn.cancel', { sessionId, turnId });
  }
  async respondPermission(requestId: string, decision: PermissionDecision): Promise<void> {
    await this.request('permission.respond', { requestId, decision });
  }
  async setConfig(key: string, value: unknown): Promise<void> {
    await this.request('config.set', { key, value });
  }
  getConfig(key: string): Promise<ConfigGetResult> {
    return this.request('config.get', { key });
  }
  /** Model ids the configured provider key can use (core fetches them; the key never reaches the client). */
  listModels(providerId?: string): Promise<ModelsListResult> {
    return this.request('models.list', providerId ? { providerId } : undefined);
  }
  async setProvider(provider: ProviderConfig): Promise<void> {
    await this.setConfig('provider', provider);
  }
  sessionMessages(sessionId: string): Promise<{ messages: HistoryMessage[] }> {
    return this.request('session.messages', { sessionId });
  }
  async renameSession(sessionId: string, title: string): Promise<void> {
    await this.request('session.rename', { sessionId, title });
  }
  async deleteSession(sessionId: string): Promise<void> {
    await this.request('session.delete', { sessionId });
  }
  compact(sessionId: string, instructions?: string, model?: string): Promise<SessionCompactResult> {
    return this.request('session.compact', {
      sessionId,
      ...(instructions ? { instructions } : {}),
      ...(model ? { model } : {}),
    });
  }
  replay(sessionId: string, afterSeq = 0): Promise<EventsReplayResult> {
    return this.request('events.replay', { sessionId, afterSeq });
  }

  /**
   * Send a user turn and return a stream of its events. The stream is
   * registered before `turn.send` is issued so no early event can be missed.
   */
  async sendTurn(params: TurnSendParams): Promise<TurnStream> {
    if (this.reconnecting) await this.reconnecting;
    await this.start();
    const collector = this.addCollector(params.sessionId);
    try {
      const { turnId } = await this.rawRequest('turn.send', params);
      collector.turnId = collector.stream.turnId = turnId;
      const buffered = collector.buffer.splice(0).filter((e) => e.turnId === turnId);
      for (const e of buffered) this.deliver(collector, e);
      return collector.stream;
    } catch (err) {
      this.removeCollector(collector);
      collector.stream.end();
      throw err;
    }
  }

  /** Observe every session event (after de-duplication). Returns unsubscribe. */
  onEvent(cb: (e: CoreEvent) => void): () => void {
    this.listeners.add(cb);
    return () => this.listeners.delete(cb);
  }

  // ---- event plumbing ----

  private addCollector(sessionId: string): Collector {
    const collector: Collector = {
      sessionId,
      turnId: null,
      buffer: [],
      stream: new TurnStream(sessionId, () => this.removeCollector(collector)),
    };
    this.collectors.add(collector);
    return collector;
  }

  private removeCollector(c: Collector): void {
    this.collectors.delete(c);
  }

  private deliver(c: Collector, e: CoreEvent): void {
    c.stream.push(e);
    if (isTerminalEvent(e)) {
      this.removeCollector(c);
      c.stream.end();
    }
  }

  private failCollector(c: Collector, message: string): void {
    this.removeCollector(c);
    c.stream.push({
      sessionId: c.sessionId,
      turnId: c.turnId,
      seq: -1,
      type: 'error',
      error: message,
    });
    c.stream.end();
  }

  private handleWireEvent(e: CoreWireEvent): void {
    if (e.type === 'events_lagged') {
      void this.replayActiveSessions();
      return;
    }
    this.dispatch(e);
  }

  private dispatch(e: CoreEvent): void {
    const last = this.lastSeq.get(e.sessionId) ?? 0;
    if (typeof e.seq === 'number' && e.seq <= last) return; // duplicate (live vs replay)
    this.lastSeq.set(e.sessionId, e.seq);
    if (e.turnId) {
      if (isTerminalEvent(e)) this.openTurns.delete(e.sessionId);
      else this.openTurns.set(e.sessionId, e.turnId);
    }
    if (e.type === 'agent_started') {
      this.activeWorkers.set(e.agentId, {
        agentSessionId: e.agentSessionId,
        parentSessionId: e.parentSessionId || e.sessionId,
      });
    } else if (e.type === 'agent_finished') {
      const worker = this.activeWorkers.get(e.agentId);
      if (worker) this.openTurns.delete(worker.agentSessionId);
      this.activeWorkers.delete(e.agentId);
    }
    for (const cb of this.listeners) cb(e);
    for (const c of [...this.collectors]) {
      if (c.sessionId !== e.sessionId) continue;
      if (c.turnId === null) c.buffer.push(e);
      else if (e.turnId === c.turnId) this.deliver(c, e);
    }
  }

  private activeSessionIds(): string[] {
    const ids = new Set<string>(this.openTurns.keys());
    for (const c of this.collectors) ids.add(c.sessionId);
    for (const w of this.activeWorkers.values()) ids.add(w.agentSessionId);
    return [...ids];
  }

  private async replayActiveSessions(): Promise<void> {
    const seen = new Set<string>();
    const pending = this.activeSessionIds();
    while (pending.length > 0) {
      const sessionId = pending.shift()!;
      if (seen.has(sessionId)) continue;
      seen.add(sessionId);
      try {
        const res = await this.rawRequest('events.replay', {
          sessionId,
          afterSeq: this.lastSeq.get(sessionId) ?? 0,
        });
        if (res.truncated) {
          this.failSession(sessionId, 'event replay truncated; reload the session');
          continue;
        }
        for (const ev of res.events) this.dispatch(ev);
        // Replay any workers discovered when the parent replay contained agent_started.
        for (const id of this.activeSessionIds()) {
          if (!seen.has(id)) pending.push(id);
        }
      } catch {
        // best effort; live events keep flowing
      }
    }
  }

  /** A lost turn without a collector: only the listeners can hear that it is over. */
  private failOpenTurn(sessionId: string, message: string): void {
    const turnId = this.openTurns.get(sessionId);
    if (!turnId) return;
    this.openTurns.delete(sessionId);
    if ([...this.collectors].some((c) => c.sessionId === sessionId && c.turnId === turnId)) return;
    for (const cb of this.listeners) cb({ sessionId, turnId, seq: -1, type: 'error', error: message });
  }

  private failSession(sessionId: string, message: string): void {
    this.failOpenTurn(sessionId, message);
    for (const c of [...this.collectors]) {
      if (c.sessionId === sessionId) this.failCollector(c, message);
    }
    for (const [agentId, w] of [...this.activeWorkers]) {
      if (w.agentSessionId === sessionId || w.parentSessionId === sessionId) {
        this.activeWorkers.delete(agentId);
      }
    }
  }

  // ---- reconnect ----

  private handleExit(info: CoreExitInfo): void {
    if (this.stopping) return;
    this.ready = null;
    if (this.reconnecting) return;
    this.reconnecting = this.reconnect(info).finally(() => {
      this.reconnecting = null;
    });
  }

  private async reconnect(info: CoreExitInfo): Promise<void> {
    const reason = `core exited (code ${info.code ?? 'unknown'}${info.reason ? `: ${info.reason}` : ''})`;
    for (let attempt = 0; attempt < this.maxReconnectAttempts; attempt++) {
      if (attempt > 0 || this.reconnectDelayMs > 0) await delay(this.reconnectDelayMs);
      try {
        this.ready = this.startAndInitialize();
        await this.ready;
        await this.recover();
        return;
      } catch {
        this.ready = null;
      }
    }
    for (const id of [...this.openTurns.keys()]) this.failOpenTurn(id, `${reason}; reconnect failed`);
    for (const c of [...this.collectors]) this.failCollector(c, `${reason}; reconnect failed`);
    this.activeWorkers.clear();
    this.lastSeq.clear();
  }

  /** Replay missed events for sessions with an in-flight turn; detect a restarted core. */
  private async recover(): Promise<void> {
    const active = new Set(this.activeSessionIds());
    for (const sessionId of [...this.lastSeq.keys()]) {
      if (!active.has(sessionId)) this.lastSeq.delete(sessionId);
    }
    for (const sessionId of active) {
      const tracked = this.lastSeq.get(sessionId) ?? 0;
      let lost = false;
      try {
        const res = await this.rawRequest('events.replay', { sessionId, afterSeq: tracked });
        if (res.truncated) {
          this.failSession(sessionId, 'event replay truncated; reload the session');
          continue;
        }
        for (const ev of res.events) this.dispatch(ev);
        if (this.openTurns.has(sessionId) || [...this.collectors].some((c) => c.sessionId === sessionId && c.turnId)) {
          const resumed = await this.rawRequest('session.resume', { sessionId });
          lost = resumed.lastSeq < (this.lastSeq.get(sessionId) ?? 0);
        }
      } catch {
        lost = true;
      }
      if (lost) {
        this.lastSeq.delete(sessionId);
        this.failSession(sessionId, 'core restarted; the running turn was lost');
      }
    }
  }
}

function delay(ms: number): Promise<void> {
  return ms > 0 ? new Promise((r) => setTimeout(r, ms)) : Promise.resolve();
}
