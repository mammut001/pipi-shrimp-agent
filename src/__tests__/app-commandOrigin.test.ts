/**
 * Slash commands that wait (for the CLI, a dialog, the core) belong to the chat they were typed
 * in, whichever chat is open when they finish. Also the `/goal` and `/orchestrate` arguments.
 */
import type { Host } from '@/core/host';
import type { SessionSummary } from '@/core/protocol';
import { boot, currentChat, flushEvents, openSession, startDraft, submit, useApp } from '@/store/app';
import { ev, FakeTransport, tick } from './fakeTransport';

const summary = (sessionId: string): SessionSummary => ({
  sessionId,
  title: sessionId,
  createdAt: 1,
  updatedAt: 1,
  projectFolder: `/work/${sessionId}`,
  model: null,
});

/** Holds the next `plugin expand` or `session.compact` until opened. */
let gate: Promise<void> | null = null;
const hold = () => {
  let open!: () => void;
  gate = new Promise<void>((r) => (open = r));
  return () => {
    gate = null;
    open();
  };
};

const t = new FakeTransport();
t.handlers['session.list'] = () => ({ sessions: [summary('a'), summary('b')] });
t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
t.handlers['session.resume'] = (p: { sessionId: string }) => ({ sessionId: p.sessionId, session: summary(p.sessionId), messageCount: 0, lastSeq: 0 });
t.handlers['session.messages'] = () => ({ messages: [] });
t.handlers['turn.send'] = () => ({ turnId: 't1' });
t.handlers['session.compact'] = async () => {
  await gate;
  return { compacted: false, reason: 'short' };
};

const host: Host = {
  transport: t,
  async cli(args) {
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: 'openai', style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: {} }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') return { ok: true, stdout: '[]', stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'expand') {
      await gate;
      return { ok: true, stdout: JSON.stringify({ prompt: 'expanded', notice: '' }), stderr: '' };
    }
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
const texts = (id: string) => useApp.getState().chats[id].blocks.map((b) => ('text' in b ? b.text : ''));
let seq = 0;

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await openSession('b');
  await openSession('a');
  await settle();
});

it('a plugin command starts its turn in the chat it was typed in', async () => {
  await openSession('a');
  const open = hold();
  const done = submit('/browse x');
  await openSession('b');
  open();
  await settle();
  expect(t.callsOf('turn.send').at(-1)!.params.sessionId).toBe('a');
  expect(texts('a')).toContain('/browse x');
  expect(texts('b')).not.toContain('/browse x');
  t.emit(ev(++seq, { type: 'turn_complete' }, 't1', 'a'));
  await done;
  await settle();
});

it('the result of /compact is shown in the chat that was compacted', async () => {
  await openSession('a');
  const open = hold();
  const done = submit('/compact');
  await settle();
  await openSession('b');
  open();
  await done;
  expect(texts('a').at(-1)).toBe('nothing compacted: short');
  expect(texts('b')).not.toContain('nothing compacted: short');
});

it('a command of a draft that was closed is not sent; the text comes back', async () => {
  startDraft('/work/a');
  const sends = t.callsOf('turn.send').length;
  const open = hold();
  const done = submit('/browse y');
  startDraft('/work/b');
  open();
  await done;
  expect(t.callsOf('turn.send')).toHaveLength(sends);
  expect(t.callsOf('session.create')).toHaveLength(0);
  expect(currentChat()!.returned).toBe('/browse y');
  expect(currentChat()!.blocks.at(-1)).toMatchObject({ kind: 'notice' });
});

it('/goal stop, off and cancel clear the goal instead of queueing one', async () => {
  await openSession('b');
  for (const word of ['stop', 'off', 'cancel']) {
    useApp.setState((s) => ({ chats: { ...s.chats, b: { ...s.chats.b, busy: true, goal: { condition: 'x', turns: 1 } } } }));
    await submit(`/goal ${word}`);
    expect(currentChat()!.goal).toBeNull();
    expect(currentChat()!.queued).toEqual([]);
  }
  // Only the whole argument: this one is a goal.
  await submit('/goal stop the flaky test');
  expect(currentChat()!.queued.map((q) => q.goal)).toEqual(['stop the flaky test']);
  useApp.setState((s) => ({ chats: { ...s.chats, b: { ...s.chats.b, busy: false, queued: [] } } }));
});

it('/orchestrate only turns the mode on when asked to', async () => {
  const writes = () => t.callsOf('config.set').filter((c) => c.params.key === 'orchestrator');
  await submit('/orchestrate disable');
  await submit('/orchestrate false');
  expect(writes().map((c) => c.params.value.enabled)).toEqual([false, false]);
  await submit('/orchestrate worker some-model');
  expect(currentChat()!.blocks.at(-1)).toMatchObject({ text: expect.stringContaining('Agents panel') });
  await submit('/orchestrate nonsense');
  expect(currentChat()!.blocks.at(-1)).toMatchObject({ text: 'usage: /orchestrate [on|off|status]' });
  expect(writes()).toHaveLength(2);
  await submit('/orchestrate enable');
  expect(writes().at(-1)!.params.value.enabled).toBe(true);
});
