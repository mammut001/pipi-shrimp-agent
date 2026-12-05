import { CoreClient } from '../CoreClient';
import { CapabilityRegistry, type CapabilityHandler } from '../capabilities/registry';
import { createBrowserCapability, type BrowserToolExecutor } from '../capabilities/browser';
import { BROWSER_TOOL_NAMES } from '../../browser/browserTools';
import { ERROR_CODES } from '../protocol';
import { FakeTransport, tick } from './fakeTransport';

const invokeReq = (over: Record<string, unknown> = {}, id: string | number = 'cap-1') => ({
  id,
  method: 'capability.invoke',
  params: {
    capability: 'browser',
    tool: 'browser_navigate',
    arguments: { url: 'https://example.com' },
    sessionId: 's1',
    turnId: 't1',
    requestId: String(id),
    ...over,
  },
});

function fakeExecutor(impl?: BrowserToolExecutor['executeBatch']) {
  const calls: Array<{ requests: any[]; options: any }> = [];
  const executor: BrowserToolExecutor = {
    executeBatch: async (requests, options) => {
      calls.push({ requests, options });
      if (impl) return impl(requests, options);
      return { results: [{ id: requests[0].id, content: 'navigated', is_error: false }] };
    },
  };
  return { executor, calls };
}

function setup(executor?: BrowserToolExecutor) {
  const t = new FakeTransport();
  const registry = new CapabilityRegistry().register(createBrowserCapability({ executor }));
  const client = new CoreClient(t, { reconnectDelayMs: 0, capabilityRegistry: registry });
  return { t, client, registry };
}

describe('capability advertisement', () => {
  it('advertises registry capabilities next to the base ones', async () => {
    const { t, client } = setup();
    await client.start();
    expect(t.callsOf('initialize')[0].params.capabilities).toEqual(['permission.prompt', 'browser', 'tool_gate']);
  });

  it('does not advertise browser without a registry (non-Tauri)', async () => {
    const t = new FakeTransport();
    const client = new CoreClient(t, { reconnectDelayMs: 0 });
    await client.start();
    expect(t.callsOf('initialize')[0].params.capabilities).toEqual(['permission.prompt', 'tool_gate']);
  });
});

describe('capability.invoke dispatch', () => {
  it('runs the existing executor, pinned to browser tools, and responds with the result', async () => {
    const { executor, calls } = fakeExecutor();
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq());
    await tick();
    await tick();
    expect(calls).toHaveLength(1);
    expect(calls[0].requests).toEqual([
      { id: 'cap-1', name: 'browser_navigate', arguments: { url: 'https://example.com' } },
    ]);
    expect(calls[0].options.sessionId).toBe('s1');
    expect(calls[0].options.allowedTools).toEqual([...BROWSER_TOOL_NAMES]);
    expect(t.responses).toEqual([
      { id: 'cap-1', outcome: { result: { content: 'navigated', isError: false } } },
    ]);
  });

  it('propagates tool-level errors as isError results', async () => {
    const { executor } = fakeExecutor(async (r) => ({
      results: [{ id: r[0].id, content: 'browser not connected', is_error: true }],
    }));
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq());
    await tick();
    await tick();
    expect(t.responses[0].outcome).toEqual({ result: { content: 'browser not connected', isError: true } });
  });

  it('turns executor exceptions into JSON-RPC errors', async () => {
    const { executor } = fakeExecutor(async () => {
      throw new Error('boom');
    });
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq());
    await tick();
    await tick();
    expect(t.responses[0].outcome).toEqual({ error: { code: ERROR_CODES.INTERNAL_ERROR, message: 'boom' } });
  });

  it('rejects non-browser tools and unknown capabilities without touching the executor', async () => {
    const { executor, calls } = fakeExecutor();
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq({ tool: 'execute_command', arguments: { command: 'rm -rf /' } }, 'cap-2'));
    t.coreRequest(invokeReq({ capability: 'filesystem' }, 'cap-3'));
    await tick();
    await tick();
    expect(calls).toHaveLength(0);
    for (const r of t.responses) {
      expect((r.outcome as any).error.code).toBe(ERROR_CODES.CAPABILITY_UNAVAILABLE);
    }
    expect(t.responses.map((r) => r.id)).toEqual(['cap-2', 'cap-3']);
  });

  it('rejects malformed params, unknown methods, and clients without a registry', async () => {
    const { t, client } = setup(fakeExecutor().executor);
    await client.start();
    t.coreRequest({ id: 'a', method: 'capability.invoke', params: { tool: 'browser_click' } });
    t.coreRequest({ id: 'b', method: 'something.else', params: {} });
    await tick();
    expect((t.responses[0].outcome as any).error.code).toBe(ERROR_CODES.INVALID_PARAMS);
    expect((t.responses[1].outcome as any).error.code).toBe(ERROR_CODES.METHOD_NOT_FOUND);

    const t2 = new FakeTransport();
    const bare = new CoreClient(t2, { reconnectDelayMs: 0 });
    await bare.start();
    t2.coreRequest(invokeReq());
    await tick();
    expect((t2.responses[0].outcome as any).error.code).toBe(ERROR_CODES.CAPABILITY_UNAVAILABLE);
  });
});

describe('cancellation', () => {
  function hanging(): { executor: BrowserToolExecutor; release: () => void } {
    let release!: () => void;
    const gate = new Promise<void>((r) => (release = r));
    return {
      release: () => release(),
      executor: {
        executeBatch: async (requests) => {
          await gate;
          return { results: [{ id: requests[0].id, content: 'late', is_error: false }] };
        },
      },
    };
  }

  it('capability.cancel aborts the wait and answers with a cancelled error result', async () => {
    const { executor, release } = hanging();
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq());
    await tick();
    expect(t.responses).toHaveLength(0);
    t.coreRequest({ method: 'capability.cancel', params: { requestId: 'cap-1', sessionId: 's1', turnId: 't1' } });
    await tick();
    expect(t.responses).toEqual([{ id: 'cap-1', outcome: { result: { content: 'cancelled', isError: true } } }]);
    release(); // the browser action finishing later must not produce a second response
    await tick();
    expect(t.responses).toHaveLength(1);
  });

  it('core exit aborts in-flight calls', async () => {
    const { executor } = hanging();
    const { t, client } = setup(executor);
    await client.start();
    t.coreRequest(invokeReq());
    await tick();
    t.exit({ code: 1 });
    await tick();
    expect(t.responses[0].outcome).toEqual({ result: { content: 'cancelled', isError: true } });
  });

  it('cancel for an unknown request id is a no-op', async () => {
    const { t, client, registry } = setup(fakeExecutor().executor);
    await client.start();
    expect(registry.cancel('nope')).toBe(false);
    t.coreRequest({ method: 'capability.cancel', params: { requestId: 'nope' } });
    await tick();
    expect(t.responses).toHaveLength(0);
  });
});

describe('registry', () => {
  it('only runs tools a handler declared', async () => {
    const handler: CapabilityHandler = {
      capability: 'x',
      tools: ['x_a'],
      invoke: async () => ({ content: 'ok', isError: false }),
    };
    const reg = new CapabilityRegistry().register(handler);
    const base = { capability: 'x', arguments: {}, sessionId: 's', turnId: 't', requestId: 'r' };
    await expect(reg.invoke({ ...base, tool: 'x_a' })).resolves.toEqual({ content: 'ok', isError: false });
    await expect(reg.invoke({ ...base, tool: 'x_b' })).rejects.toMatchObject({
      code: ERROR_CODES.CAPABILITY_UNAVAILABLE,
    });
  });
});
