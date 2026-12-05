import {
  CAPABILITY_TOOL_GATE,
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
  type RunStartParams,
  type RunStartResult,
  type SessionCreateParams,
  type SessionCreateResult,
  type SessionListResult,
  type SessionResumeResult,
  type ToolGateParams,
  type ToolGateResult,
  type TurnCancelResult,
  type TurnSendParams,
} from './protocol';
import { toRpcError, type CoreTransport } from './Transport';
import { CapabilityError, isInvokeParams, type CapabilityRegistry } from './capabilities/registry';

/** Answers `tool.gate` for one session. Throwing or rejecting counts as a denial (fail closed). */
export type ToolGateHandler = (params: ToolGateParams) => ToolGateResult | Promise<ToolGateResult>;

export interface CoreClientOptions {
  client?: ClientKind;
  capabilities?: string[];
  /**
   * Capabilities this client provides to the core (e.g. `browser`). Their
   * names are advertised in `initialize`; `capability.invoke` requests from
   * the core are dispatched here.
   */
  capabilityRegistry?: CapabilityRegistry;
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
  private readonly baseCapabilities: string[];
  private readonly capabilityRegistry: CapabilityRegistry | null;
  private readonly maxReconnectAttempts: number;
  private readonly reconnectDelayMs: number;

  private ready: Promise<InitializeResult> | null = null;
  private initResult: InitializeResult | null = null;
  private generationCount = 0;
  private reconnecting: Promise<void> | null = null;
  private stopping = false;
  private readonly lastSeq = new Map<string, number>();
  private readonly collectors = new Set<Collector>();
  private readonly listeners = new Set<(e: CoreEvent) => void>();
  private readonly unsubs: Array<() => void> = [];
  private readonly toolGates = new Map<string, ToolGateHandler>();

  constructor(
    private readonly transport: CoreTransport,
    options: CoreClientOptions = {},
  ) {
    this.clientKind = options.client ?? 'desktop';
    this.baseCapabilities = options.capabilities ?? ['permission.prompt'];
    this.capabilityRegistry = options.capabilityRegistry ?? null;
    this.maxReconnectAttempts = options.maxReconnectAttempts ?? 3;
    this.reconnectDelayMs = options.reconnectDelayMs ?? 250;
    this.unsubs.push(
      transport.onEvent((e) => this.handleWireEvent(e)),
      transport.onExit((info) => this.handleExit(info)),
    );
    if (transport.onRequest) {
      this.unsubs.push(transport.onRequest((req) => void this.handleCoreRequest(req)));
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
    this.capabilityRegistry?.cancelAll();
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
      capabilities: this.advertisedCapabilities(),
    })) as InitializeResult;
    this.initResult = result;
    this.generationCount += 1;
    return result;
  }

  /** Base capabilities plus everything the registry provides (de-duplicated). */
  private advertisedCapabilities(): string[] {
    return [
      ...new Set([
        ...this.baseCapabilities,
        ...(this.capabilityRegistry?.capabilities() ?? []),
        CAPABILITY_TOOL_GATE,
      ]),
    ];
  }

  /**
   * Answer the core's `tool.gate` requests for `sessionId` with `handler` until
   * the returned function is called. Without a registered handler the core's
   * request is denied.
   */
  registerToolGate(sessionId: string, handler: ToolGateHandler): () => void {
    this.toolGates.set(sessionId, handler);
    return () => {
      if (this.toolGates.get(sessionId) === handler) this.toolGates.delete(sessionId);
    };
  }

  private async answerToolGate(params: unknown): Promise<ToolGateResult> {
    const p = params as Partial<ToolGateParams> | null | undefined;
    const tool = typeof p?.tool === 'string' ? p.tool : 'unknown';
    const handler = typeof p?.sessionId === 'string' ? this.toolGates.get(p.sessionId) : undefined;
    if (!handler) {
      return { allow: false, reason: `No tool gate is registered for this session; "${tool}" was refused.` };
    }
    try {
      const result = await handler(p as ToolGateParams);
      if (!result || typeof result.allow !== 'boolean') {
        return { allow: false, reason: `Tool gate returned an invalid answer; "${tool}" was refused.` };
      }
      return result;
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      return { allow: false, reason: `Tool gate failed (${message}); "${tool}" was refused.` };
    }
  }

  // ---- core -> client requests ----

  private async handleCoreRequest(req: CoreRequest): Promise<void> {
    const registry = this.capabilityRegistry;
    if (req.method === 'capability.cancel') {
      const requestId = (req.params as { requestId?: unknown } | undefined)?.requestId;
      if (registry && typeof requestId === 'string') registry.cancel(requestId);
      return;
    }
    if (req.id === undefined || req.id === null) return; // unknown notification
    const reply = async (outcome: Parameters<NonNullable<CoreTransport['respond']>>[1]) => {
      try {
        await this.transport.respond?.(req.id as string | number, outcome);
      } catch {
        // core gone; nothing to answer
      }
    };
    if (req.method === 'tool.gate') {
      await reply({ result: await this.answerToolGate(req.params) });
      return;
    }
    if (req.method !== 'capability.invoke') {
      await reply({ error: { code: ERROR_CODES.METHOD_NOT_FOUND, message: `method not found: ${req.method}` } });
      return;
    }
    if (!registry || !isInvokeParams(req.params)) {
      await reply({
        error: registry
          ? { code: ERROR_CODES.INVALID_PARAMS, message: 'invalid capability.invoke params' }
          : { code: ERROR_CODES.CAPABILITY_UNAVAILABLE, message: 'this client provides no capabilities' },
      });
      return;
    }
    try {
      await reply({ result: await registry.invoke(req.params) });
    } catch (err) {
      const error =
        err instanceof CapabilityError
          ? err.toRpcError()
          : { code: ERROR_CODES.INTERNAL_ERROR, message: err instanceof Error ? err.message : String(err) };
      await reply({ error });
    }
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
  runStart(params: RunStartParams): Promise<RunStartResult> {
    return this.request('run.start', params);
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
    for (const cb of this.listeners) cb(e);
    for (const c of [...this.collectors]) {
      if (c.sessionId !== e.sessionId) continue;
      if (c.turnId === null) c.buffer.push(e);
      else if (e.turnId === c.turnId) this.deliver(c, e);
    }
  }

  private activeSessionIds(): string[] {
    return [...new Set([...this.collectors].map((c) => c.sessionId))];
  }

  private async replayActiveSessions(): Promise<void> {
    for (const sessionId of this.activeSessionIds()) {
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
      } catch {
        // best effort; live events keep flowing
      }
    }
  }

  private failSession(sessionId: string, message: string): void {
    for (const c of [...this.collectors]) {
      if (c.sessionId === sessionId) this.failCollector(c, message);
    }
  }

  // ---- reconnect ----

  private handleExit(info: CoreExitInfo): void {
    // The core that sent in-flight capability calls is gone: stop waiting on the browser.
    this.capabilityRegistry?.cancelAll();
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
    for (const c of [...this.collectors]) this.failCollector(c, `${reason}; reconnect failed`);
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
        if ([...this.collectors].some((c) => c.sessionId === sessionId && c.turnId)) {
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
