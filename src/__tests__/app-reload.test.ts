/**
 * Reading a session again (the CLI shares the database, and a read can fail), and a reload from
 * the CLI leaving the chat on screen.
 */
import type { Host } from '@/core/host';
import type { HistoryMessage, SessionSummary } from '@/core/protocol';
import { boot, currentChat, openSession, retry, startDraft, useApp } from '@/store/app';
import { FakeTransport, tick } from './fakeTransport';

let updatedAt = 1;
let history: HistoryMessage[] = [{ role: 'user', content: 'one' }];
let failRead = false;
/** Runs while `session.messages` is being answered. */
let duringRead: (() => void) | null = null;

const summary = (): SessionSummary => ({ sessionId: 's1', title: 's1', createdAt: 1, updatedAt, projectFolder: '/work/app', model: null });

const t = new FakeTransport();
t.handlers['session.list'] = () => ({ sessions: [summary()] });
t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
t.handlers['session.resume'] = () => ({ sessionId: 's1', session: summary(), messageCount: 0, lastSeq: 0 });
t.handlers['session.messages'] = () => {
  if (failRead) throw new Error('database is busy');
  duringRead?.();
  return { messages: history };
};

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

const users = () => currentChat()!.blocks.flatMap((b) => (b.kind === 'user' ? [b.text] : []));
const reads = () => t.callsOf('session.messages').length;

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  for (let i = 0; i < 5; i++) await tick();
});

it('a failed open is read again the next time', async () => {
  failRead = true;
  await openSession('s1');
  expect(currentChat()!.blocks).toEqual([{ kind: 'notice', text: 'could not open the session: database is busy' }]);
  failRead = false;
  await openSession('s1');
  expect(currentChat()!.blocks).toEqual([{ kind: 'user', text: 'one' }]);
});

it('is read again only when the stored session changed', async () => {
  const before = reads();
  await openSession('s1');
  expect(reads()).toBe(before);
  history = [...history, { role: 'user', content: 'from the CLI' }];
  updatedAt = 2;
  await openSession('s1');
  expect(users()).toEqual(['one', 'from the CLI']);
});

it('a busy chat or one with queued messages is left alone', async () => {
  history = [...history, { role: 'user', content: 'later' }];
  updatedAt = 3;
  const chat = useApp.getState().chats.s1;
  const before = reads();
  for (const state of [{ busy: true }, { queued: [{ text: 'q', prompt: 'q' }] }]) {
    useApp.setState({ chats: { s1: { ...chat, ...state } } });
    await openSession('s1');
  }
  expect(reads()).toBe(before);
  useApp.setState({ chats: { s1: chat } });
});

it('keeps what was added while the read ran, and reads again next time', async () => {
  duringRead = () => {
    const chat = useApp.getState().chats.s1;
    useApp.setState({ chats: { s1: { ...chat, blocks: [...chat.blocks, { kind: 'user', text: 'typed meanwhile' }] } } });
  };
  await openSession('s1');
  duringRead = null;
  expect(users()).toEqual(['one', 'from the CLI', 'typed meanwhile']);
  await openSession('s1');
  expect(users()).toEqual(['one', 'from the CLI', 'later']);
});

it('a reload keeps the draft, its folder and the screen', async () => {
  localStorage.setItem('pipishrimp.lastFolder', '/work/other');
  startDraft('/work/app');
  const { draft } = useApp.getState();
  const phases: string[] = [];
  const stop = useApp.subscribe((s) => phases.push(s.phase));
  await retry();
  stop();
  expect(useApp.getState().draft).toBe(draft);
  expect(phases.every((p) => p === 'ready')).toBe(true);
});
