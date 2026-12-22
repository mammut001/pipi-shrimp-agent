/**
 * A turn lost with the core: CoreClient writes a synthetic error (seq -1) into the turn's stream
 * instead of broadcasting it, so the app store has to take it from the stream itself.
 */
import type { Host } from '@/core/host';
import type { SessionSummary } from '@/core/protocol';
import { boot, currentChat, flushEvents, submit, useApp } from '@/store/app';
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
t.handlers['session.create'] = () => ({ sessionId: 's1', session });
t.handlers['turn.send'] = () => ({ turnId: 't1' });
// The restarted core no longer has the turn.
t.handlers['events.replay'] = () => ({ events: [], truncated: false });
t.handlers['session.resume'] = () => ({ sessionId: 's1', session, messageCount: 0, lastSeq: 0 });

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

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await settle();
});

it('a lost turn ends with the error block: not busy, and the permission card is gone', async () => {
  const turn = submit('hi');
  await settle();
  expect(currentChat()?.busy).toBe(true);
  expect(t.callsOf('turn.send')).toHaveLength(1);

  t.emit(
    ev(
      1,
      { type: 'permission_request', requestId: 'p1', tool: { id: 'c1', name: 'bash', arguments: '{}' }, risk: 'high' },
      't1',
      's1',
    ),
  );
  await settle();
  expect(currentChat()?.pending).toMatchObject({ requestId: 'p1' });

  t.exit({ code: 1 });
  await turn;
  await settle();

  const chat = currentChat();
  if (!chat) throw new Error('the chat is gone');
  expect(chat.busy).toBe(false);
  expect(chat.pending).toBeNull();
  const last = chat.blocks.at(-1);
  expect(last?.kind).toBe('error');
  if (last?.kind === 'error') expect(last.text).toMatch(/lost/);
  expect(useApp.getState().currentId).toBe('s1');
});
