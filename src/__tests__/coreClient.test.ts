import { CoreClient } from '@/core/CoreClient';
import type { CoreEvent } from '@/core/protocol';
import { CoreRpcError, toRpcError } from '@/core/Transport';
import { collect, ev, FakeTransport, tick } from './fakeTransport';

function setup(opts = {}) {
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0, ...opts });
  return { t, client };
}

describe('CoreClient', () => {
  it('initializes lazily and streams a turn filtered by turnId', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => {
      // events racing ahead of the response, plus another turn's event
      t.emit(ev(1, { type: 'text_delta', content: 'a' }));
      t.emit(ev(2, { type: 'text_delta', content: 'other' }, 'other-turn'));
      return { turnId: 't1' };
    };
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    expect(t.callsOf('initialize')).toHaveLength(1);
    expect(stream.turnId).toBe('t1');
    t.emit(ev(3, { type: 'text_delta', content: 'b' }));
    t.emit(ev(4, { type: 'turn_complete', tokenUsage: { inputTokens: 1, outputTokens: 2, model: 'm' } }));
    const events = await collect(stream);
    expect(events.map((e) => e.type)).toEqual(['text_delta', 'text_delta', 'turn_complete']);
  });

  it('ignores duplicate seq and ends on error terminal event', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    t.emit(ev(1, { type: 'text_delta', content: 'a' }));
    t.emit(ev(1, { type: 'text_delta', content: 'a' }));
    t.emit(ev(2, { type: 'error', error: 'boom' }));
    const events = await collect(stream);
    expect(events).toHaveLength(2);
  });

  it('parses JSON-string rejections into CoreRpcError', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => {
      throw toRpcError(JSON.stringify({ code: -32001, message: 'busy' }));
    };
    await expect(client.sendTurn({ sessionId: 's', text: 'x' })).rejects.toMatchObject({
      name: 'CoreRpcError',
      code: -32001,
    });
    expect(toRpcError('plain')).not.toBeInstanceOf(CoreRpcError);
  });

  it('typed wrappers call the right methods', async () => {
    const { t, client } = setup();
    t.handlers['session.list'] = () => ({ sessions: [] });
    t.handlers['config.get'] = () => ({ key: 'provider', value: null });
    t.handlers['events.replay'] = () => ({ events: [], truncated: false });
    t.handlers['session.messages'] = () => ({ messages: [] });
    t.handlers['session.rename'] = () => ({});
    t.handlers['session.delete'] = () => ({ deleted: true });
    t.handlers['session.compact'] = () => ({ compacted: false, beforeTokens: 0, afterTokens: 0, summarizedMessages: 0 });
    await client.listSessions();
    await client.getConfig('provider');
    await client.setProvider({ id: 'anthropic', style: 'anthropic' });
    await client.replay('s', 3);
    await client.sessionMessages('s');
    await client.renameSession('s', 'T');
    await client.deleteSession('s');
    await client.compact('s', 'keep names');
    await client.respondPermission('p1', 'allow_once');
    await client.cancelTurn('s');
    expect(t.calls.map((c) => c.method)).toEqual([
      'initialize', 'session.list', 'config.get', 'config.set', 'events.replay',
      'session.messages', 'session.rename', 'session.delete', 'session.compact',
      'permission.respond', 'turn.cancel',
    ]);
    expect(t.callsOf('session.compact')[0].params).toEqual({ sessionId: 's', instructions: 'keep names' });
    expect(t.callsOf('events.replay')[0].params).toEqual({ sessionId: 's', afterSeq: 3 });
  });

  it('reconnects on core-exit, re-initializes and replays missed events', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    t.emit(ev(1, { type: 'text_delta', content: 'a' }));
    t.handlers['events.replay'] = (p) => {
      expect(p.afterSeq).toBe(1);
      return {
        events: [
          ev(2, { type: 'text_delta', content: 'b' }),
          ev(3, { type: 'turn_complete' }),
        ],
        truncated: false,
      };
    };
    t.handlers['session.resume'] = () => ({ lastSeq: 3 });
    t.exit({ code: 137 });
    const events = await collect(stream);
    expect(events.map((e) => e.seq)).toEqual([1, 2, 3]);
    expect(t.startCount).toBe(2);
    expect(t.callsOf('initialize')).toHaveLength(2);
    expect(client.generation).toBe(2);
  });

  it('fails the turn when the restarted core lost it', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    t.emit(ev(1, { type: 'text_delta', content: 'a' }));
    t.emit(ev(2, { type: 'text_delta', content: 'b' }));
    t.handlers['events.replay'] = () => ({ events: [], truncated: false });
    t.handlers['session.resume'] = () => ({ lastSeq: 0 });
    t.exit();
    const events = await collect(stream);
    const last = events[events.length - 1];
    expect(last.type).toBe('error');
    expect((last as any).error).toMatch(/lost/);
  });

  it('fails turns when reconnect attempts are exhausted', async () => {
    const { t, client } = setup({ maxReconnectAttempts: 2 });
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    t.failStarts = 5;
    t.exit({ code: 1, reason: 'crash' });
    const events = await collect(stream);
    expect(events[events.length - 1]).toMatchObject({ type: 'error' });
    expect(t.startCount).toBe(3); // initial + 2 attempts
  });

  it('replays on events_lagged', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    t.emit(ev(1, { type: 'text_delta', content: 'a' }));
    t.handlers['events.replay'] = () => ({
      events: [ev(2, { type: 'text_delta', content: 'b' }), ev(3, { type: 'turn_complete' })],
      truncated: false,
    });
    t.emit({ type: 'events_lagged' });
    await tick();
    const events = await collect(stream);
    expect(events.map((e) => e.seq)).toEqual([1, 2, 3]);
  });
  it('replays a running worker session too on events_lagged', async () => {
    const { t, client } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const stream = await client.sendTurn({ sessionId: 'core-s1', text: 'hi' });
    const seen: CoreEvent[] = [];
    client.onEvent((e) => seen.push(e));
    t.emit(
      ev(
        1,
        {
          type: 'agent_started',
          agentId: 'a1',
          parentSessionId: 'core-s1',
          agentSessionId: 'w1',
          role: 'code',
          model: 'm',
          task: 'x',
        },
        null,
      ),
    );
    const replayed: Array<{ sessionId: string; afterSeq?: number }> = [];
    t.handlers['events.replay'] = (p: { sessionId: string; afterSeq?: number }) => {
      replayed.push(p);
      // The worker's own events flow under its session id, not the parent's.
      return p.sessionId === 'w1'
        ? { events: [ev(1, { type: 'text_delta', content: 'worker text' }, null, 'w1')], truncated: false }
        : { events: [], truncated: false };
    };
    t.emit({ type: 'events_lagged' });
    for (let i = 0; i < 10; i++) await tick();
    stream.close();
    expect(replayed.map((p) => p.sessionId)).toEqual(['core-s1', 'w1']);
    expect(replayed[1].afterSeq).toBe(0);
    expect(seen.some((e) => e.sessionId === 'w1' && e.type === 'text_delta')).toBe(true);
  });

  it('replays a turn that has no stream on events_lagged, and reports it when truncated', async () => {
    const { t, client } = setup();
    await client.start();
    const seen: CoreEvent[] = [];
    client.onEvent((e) => seen.push(e));
    t.emit(ev(1, { type: 'text_delta', content: 'a' }, 'auto1'));
    t.handlers['events.replay'] = () => ({ events: [], truncated: true });
    t.emit({ type: 'events_lagged' });
    await tick();
    expect(seen[seen.length - 1]).toMatchObject({ type: 'error', turnId: 'auto1', seq: -1 });
  });

  it('initialize sends the version range and keeps the result; listModels wraps models.list', async () => {
    const { t, client } = setup();
    t.handlers.initialize = () => ({ protocolVersion: 1, minProtocolVersion: 1, maxProtocolVersion: 1, schemaVersion: 8, coreVersion: '0.1.0', tools: [] });
    t.handlers['models.list'] = (p) => ({ models: ['a', 'b'], provider: p?.providerId ?? 'anthropic' });
    expect(await client.listModels()).toEqual({ models: ['a', 'b'], provider: 'anthropic' });
    expect(await client.listModels('openai')).toEqual({ models: ['a', 'b'], provider: 'openai' });
    expect(t.callsOf('initialize')[0].params).toMatchObject({ protocolVersion: 1, minProtocolVersion: 1 });
    expect(t.callsOf('models.list').map((c) => c.params)).toEqual([undefined, { providerId: 'openai' }]);
    expect(client.coreInfo).toMatchObject({ coreVersion: '0.1.0', schemaVersion: 8 });
  });
});

it('answers core -> client requests "method not found": this client offers no capabilities', async () => {
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0 });
  await client.start();
  t.coreRequest({ id: 7, method: 'capability.invoke', params: {} });
  t.coreRequest({ method: 'capability.cancel', params: {} });
  await tick();
  expect(t.responses).toEqual([{ id: 7, outcome: { error: { code: -32601, message: 'method not found: capability.invoke' } } }]);
});
