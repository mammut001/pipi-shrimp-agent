import { CoreClient } from '../CoreClient';
import {
  extractLastUserText,
  mapCoreError,
  getCoreSessionId,
  resetCoreChatState,
  runCoreChatTurn,
  type CoreChatDeps,
} from '../coreChatRuntime';
import { CoreRpcError } from '../Transport';
import { adaptCoreEvent } from '../coreEventAdapter';
import type { EngineEvent } from '../../../core/types';
import { useOrchestratorStore } from '../../../store/orchestratorStore';
import { collect, ev, FakeTransport, tick } from './fakeTransport';

const provider = { id: 'anthropic', style: 'anthropic', baseUrl: 'https://x', model: 'm', apiKey: 'sk-secret' };

function setup(over: Partial<CoreChatDeps> = {}) {
  resetCoreChatState();
  seqCounter = 0;
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0 });
  const deps: CoreChatDeps = {
    client,
    getProvider: () => provider,
    requestPermission: async () => 'allow_once',
    ...over,
  };
  return { t, client, deps };
}

/** Emit scripted events right after turn.send responds. */
let seqCounter = 0;
function scriptTurn(t: FakeTransport, events: Array<Record<string, unknown>>) {
  t.handlers['turn.send'] = () => {
    setTimeout(() => events.forEach((b) => t.emit(ev(++seqCounter, b))), 0);
    return { turnId: 't1' };
  };
}

describe('runCoreChatTurn', () => {
  it('streams a full turn as EngineEvents with provider handoff and session mapping', async () => {
    const { t, deps } = setup();
    scriptTurn(t, [
      { type: 'reasoning_delta', content: 'hm' },
      { type: 'text_delta', content: 'hello' },
      { type: 'turn_complete', tokenUsage: { inputTokens: 10, outputTokens: 5, model: 'm' } },
    ]);
    const out = await collect(
      runCoreChatTurn(deps, {
        sessionId: 'ts-1',
        messages: [{ role: 'user', content: 'first' }, { role: 'assistant', content: 'x' }, { role: 'user', content: 'hi' }],
        projectRoot: '/work',
      }),
    );
    expect(out.map((e) => e.type)).toEqual(['reasoning_delta', 'text_delta', 'turn_complete']);
    expect(out[2]).toMatchObject({
      sessionId: 'ts-1',
      turnId: 't1',
      tokenUsage: { input_tokens: 10, output_tokens: 5, model: 'm' },
    });
    expect(t.callsOf('config.set')[0].params).toEqual({ key: 'provider', value: provider });
    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: '/work' });
    expect(t.callsOf('turn.send')[0].params).toMatchObject({ sessionId: 'core-s1', text: 'hi' });
    expect(getCoreSessionId('ts-1')).toBe('core-s1');

    // second turn: provider unchanged and session reused
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-1', text: 'again' }));
    expect(t.callsOf('config.set')).toHaveLength(1);
    expect(t.callsOf('session.create')).toHaveLength(1);
  });

  it('after an app restart a chat resumes its core session instead of creating a new one', async () => {
    const { t, deps } = setup();
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-9', text: 'before' }));
    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(JSON.parse(localStorage.getItem('pipishrimp.coreSessionMap') ?? '{}')).toEqual({ 'ts-9': 'core-s1' });

    resetCoreChatState(true); // restart: memory gone, the stored map stays
    t.handlers['session.resume'] = (p: unknown) => ({
      sessionId: (p as { sessionId: string }).sessionId,
      session: { sessionId: 'core-s1' },
      messageCount: 4,
      lastSeq: 0,
    });
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-9', text: 'after' }));
    expect(t.callsOf('session.resume').map((c) => c.params)).toEqual([{ sessionId: 'core-s1' }]);
    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(t.callsOf('turn.send').at(-1)?.params).toMatchObject({ sessionId: 'core-s1', text: 'after' });
  });

  it('a core session that no longer exists is replaced and the stored map follows', async () => {
    const { t, deps } = setup();
    localStorage.setItem('pipishrimp.coreSessionMap', JSON.stringify({ 'ts-7': 'gone' }));
    t.handlers['session.resume'] = () => {
      throw new CoreRpcError(-32001, 'no such session');
    };
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-7', text: 'hi' }));
    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(JSON.parse(localStorage.getItem('pipishrimp.coreSessionMap') ?? '{}')).toEqual({ 'ts-7': 'core-s1' });
  });

  it('a damaged stored map is ignored', async () => {
    const { t, deps } = setup();
    localStorage.setItem('pipishrimp.coreSessionMap', '[1,2');
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-1', text: 'hi' }));
    expect(t.callsOf('session.create')).toHaveLength(1);
  });

  it('re-applies provider when it changes', async () => {
    let p = provider;
    const { t, deps } = setup({ getProvider: () => p });
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'a', text: '1' }));
    p = { ...provider, model: 'other' };
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'a', text: '2' }));
    expect(t.callsOf('config.set')).toHaveLength(2);
  });

  it('maps tool events', async () => {
    const { t, deps } = setup();
    scriptTurn(t, [
      { type: 'tool_call', tool: { id: 'c1', name: 'bash', arguments: '{"cmd":"ls"}' } },
      { type: 'tool_result', id: 'c1', content: 'denied', isError: true },
      { type: 'tools_cancelled', tools: [{ id: 'c2', name: 'bash' }], reason: 'user_cancel' },
      { type: 'status_update', message: 'working' },
      { type: 'turn_complete' },
    ]);
    const out = await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    expect(out[0]).toMatchObject({ type: 'tool_call', tool: { id: 'c1', name: 'bash', arguments: '{"cmd":"ls"}' } });
    expect(out[1]).toMatchObject({ type: 'tool_result', id: 'c1', is_error: true });
    expect(out[2]).toMatchObject({ type: 'tools_cancelled', reason: 'user_cancel' });
    expect(out[3]).toMatchObject({ type: 'status_update', message: 'working' });
  });

  it('round-trips a permission request', async () => {
    const requestPermission = jest.fn(async () => 'allow_session' as const);
    const { t, deps } = setup({ requestPermission });
    scriptTurn(t, [
      {
        type: 'permission_request', requestId: 'p1', risk: 'high', suggestedScope: 'bash',
        tool: { id: 'c1', name: 'bash', arguments: '{}' },
      },
      { type: 'tool_result', id: 'c1', content: 'ok', isError: false },
      { type: 'turn_complete' },
    ]);
    const out = await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    await tick();
    expect(out.map((e) => e.type)).toEqual(['tool_result', 'turn_complete']);
    expect(requestPermission).toHaveBeenCalledWith(expect.objectContaining({ requestId: 'p1', risk: 'high' }));
    expect(t.callsOf('permission.respond')[0].params).toEqual({ requestId: 'p1', decision: 'allow_session' });
  });

  it('denies when the permission callback throws', async () => {
    const { t, deps } = setup({ requestPermission: async () => { throw new Error('ui gone'); } });
    scriptTurn(t, [
      { type: 'permission_request', requestId: 'p1', risk: 'low', tool: { id: 'c', name: 'bash', arguments: '{}' } },
      { type: 'turn_complete' },
    ]);
    await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    await tick();
    expect(t.callsOf('permission.respond')[0].params).toEqual({ requestId: 'p1', decision: 'deny' });
  });

  it('cancels via AbortSignal', async () => {
    const { t, deps } = setup();
    const ac = new AbortController();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    t.handlers['turn.cancel'] = () => {
      t.emit(ev(1, { type: 'status_update', message: 'turn cancelled' }));
      t.emit(ev(2, { type: 'turn_complete' }));
      return { cancelled: true };
    };
    const gen = runCoreChatTurn(deps, { sessionId: 'a', text: 'x', signal: ac.signal });
    const p = collect(gen);
    await tick();
    ac.abort();
    const out = await p;
    expect(t.callsOf('turn.cancel')[0].params).toEqual({ sessionId: 'core-s1', turnId: 't1' });
    expect(out.map((e) => e.type)).toEqual(['status_update', 'turn_complete']);
  });

  it('maps SESSION_BUSY and other errors to error events', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      throw Object.assign(new Error('busy'), {});
    };
    let out: EngineEvent[] = await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    expect(out).toEqual([expect.objectContaining({ type: 'error', error: 'busy' })]);

    const { CoreRpcError } = await import('../Transport');
    t.handlers['turn.send'] = () => {
      throw new CoreRpcError({ code: -32001, message: 'session busy' });
    };
    out = await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    expect(out[0]).toMatchObject({ type: 'error', error: expect.stringContaining('already running') });
  });

  it('passes core error events through and never logs the api key', async () => {
    const spy = jest.spyOn(console, 'log').mockImplementation(() => undefined);
    const { t, deps } = setup();
    scriptTurn(t, [{ type: 'error', error: 'boom' }]);
    const out = await collect(runCoreChatTurn(deps, { sessionId: 'a', text: 'x' }));
    expect(out).toEqual([expect.objectContaining({ type: 'error', error: 'boom' })]);
    expect(JSON.stringify(spy.mock.calls)).not.toContain('sk-secret');
    spy.mockRestore();
  });

  it('resumes the bound core session after a core restart', async () => {
    const { t, deps } = setup();
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'a', text: '1' }));
    t.handlers['session.resume'] = () => ({ lastSeq: 0 });
    t.exit();
    await tick();
    await tick();
    scriptTurn(t, [{ type: 'turn_complete' }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'a', text: '2' }));
    expect(t.callsOf('session.resume').length).toBeGreaterThan(0);
    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(t.callsOf('config.set')).toHaveLength(2); // provider re-applied for new core process
  });
});

describe('adapter + helpers', () => {
  it('routes completion_update to hook and status_update', () => {
    const onCompletionUpdate = jest.fn();
    const out = adaptCoreEvent(
      ev(1, { type: 'completion_update', state: 'rejected', detail: 'tests failed' }),
      { onCompletionUpdate },
    );
    expect(onCompletionUpdate).toHaveBeenCalledWith({ state: 'rejected', detail: 'tests failed' });
    expect(out[0]).toMatchObject({ type: 'status_update', message: 'completion: rejected - tests failed' });
  });

  it('extractLastUserText handles block arrays', () => {
    expect(
      extractLastUserText([{ role: 'user', content: [{ type: 'text', text: 'a' }, { type: 'image' }, { text: 'b' }] }]),
    ).toBe('a\nb');
  });
});

describe('runCoreChatTurn orchestrator wiring', () => {
  const turn = [{ type: 'turn_complete', tokenUsage: { inputTokens: 1, outputTokens: 1, model: 'm' } }];

  it('sends orchestrator only when defined and links the chat to the core session', async () => {
    useOrchestratorStore.getState().reset();
    const { t, deps } = setup();
    t.handlers['agent.list'] = () => ({ agents: [] });
    scriptTurn(t, turn);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-1', text: 'a' }));
    expect(t.callsOf('turn.send')[0].params).not.toHaveProperty('orchestrator');
    expect(useOrchestratorStore.getState().chatToCore['ts-1']).toBe('core-s1');
    expect(t.callsOf('agent.list')).toHaveLength(0);

    scriptTurn(t, turn);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-1', text: 'b', orchestrator: { enabled: true } }));
    expect(t.callsOf('turn.send')[1].params.orchestrator).toEqual({ enabled: true });
    await tick();
    expect(t.callsOf('agent.list')[0].params).toEqual({ sessionId: 'core-s1' });
  });
});

describe('mapCoreError', () => {
  it('turns provider and version errors into what to do', () => {
    expect(mapCoreError(new CoreRpcError({ code: -32007, message: 'no provider' }))).toContain('pipishrimp login');
    const m = mapCoreError(new CoreRpcError({ code: -32602, message: 'this core speaks protocol 1..1, the client needs 2..3: update the pipishrimp CLI / unset PIPISHRIMP_BIN' }));
    expect(m).toContain('1..1');
    expect(m).toContain('unset PIPISHRIMP_BIN');
    expect(mapCoreError(new Error('x'))).toBe('x');
  });
});

describe('runCoreChatTurn systemPromptSuffix', () => {
  it('sends systemPromptSuffix only when non-empty', async () => {
    const { t, deps } = setup();
    scriptTurn(t, [{ type: 'turn_complete', tokenUsage: { inputTokens: 1, outputTokens: 1, model: 'm' } }]);
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-s', text: 'a' }));
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-s', text: 'b', systemPromptSuffix: '' }));
    await collect(runCoreChatTurn(deps, { sessionId: 'ts-s', text: 'c', systemPromptSuffix: '## Persona\nX' }));
    const sends = t.callsOf('turn.send');
    expect(sends[0].params).not.toHaveProperty('systemPromptSuffix');
    expect(sends[1].params).not.toHaveProperty('systemPromptSuffix');
    expect(sends[2].params.systemPromptSuffix).toBe('## Persona\nX');
  });
});
