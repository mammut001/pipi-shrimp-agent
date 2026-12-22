/**
 * A worker's permission request is answered by the composer's buttons too: the first queued one at
 * a time, each with its own request id, and only then the next.
 */
import type { Host } from '@/core/host';
import type { SessionSummary } from '@/core/protocol';
import { boot, flushEvents, respondPermission, useApp } from '@/store/app';
import { useOrchestratorStore } from '@/store/orchestrator';
import { ev, FakeTransport, tick } from './fakeTransport';

const session: SessionSummary = {
  sessionId: 's1',
  title: null,
  createdAt: 1,
  updatedAt: 1,
  projectFolder: '/work/app',
  model: null,
};

const t = new FakeTransport();
t.handlers['session.list'] = () => ({ sessions: [session] });
t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
t.handlers['permission.respond'] = () => ({});

const host: Host = {
  transport: t,
  async cli(args) {
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: 'openai', style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: {} }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') return { ok: true, stdout: '[]', stderr: '' };
    return { ok: true, stdout: '', stderr: '' };
  },
  pickFolder: async () => null,
  confirm: async () => true,
  installPlugin: async () => ({ installed: false, message: '' }),
};

const settle = async () => {
  for (let i = 0; i < 20; i++) await tick();
  flushEvents();
};

const queued = () => useOrchestratorStore.getState().sessions.s1?.pendingPermissions?.map((p) => p.requestId);

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await settle();
  // The chat on screen is the worker's parent session; it has no question of its own.
  useApp.setState({ currentId: 's1' });
});

it('answers the queued worker requests one by one, each with its own id', async () => {
  t.emit(
    ev(
      1,
      {
        type: 'agent_started',
        agentId: 'a1',
        parentSessionId: 's1',
        agentSessionId: 'w1',
        role: 'code',
        model: 'm',
        task: 't',
      },
      null,
      's1',
    ),
  );
  const permission = (seq: number, requestId: string) =>
    ev(
      seq,
      { type: 'permission_request', requestId, tool: { id: `c-${requestId}`, name: 'bash', arguments: '{}' }, risk: 'medium' },
      null,
      'w1',
    );
  t.emit(permission(1, 'p1'));
  t.emit(permission(2, 'p2'));
  await settle();
  expect(queued()).toEqual(['p1', 'p2']);

  await respondPermission('allow_once');
  expect(t.callsOf('permission.respond').map((c) => c.params)).toEqual([{ requestId: 'p1', decision: 'allow_once' }]);
  expect(queued()).toEqual(['p2']);

  await respondPermission('deny');
  expect(t.callsOf('permission.respond').map((c) => c.params)).toEqual([
    { requestId: 'p1', decision: 'allow_once' },
    { requestId: 'p2', decision: 'deny' },
  ]);
  expect(queued()).toEqual([]);
});
