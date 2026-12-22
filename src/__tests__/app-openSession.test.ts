/**
 * Opening a session takes two round trips (resume, then messages). While it loads there is no chat
 * for the current id: a message must wait rather than create a second session, and a session deleted
 * meanwhile must not come back when the load finishes.
 */
import type { Host } from '@/core/host';
import type { HistoryMessage, SessionResumeResult, SessionSummary } from '@/core/protocol';
import { boot, currentChat, deleteSession, openSession, submit, useApp } from '@/store/app';
import { useOrchestratorStore } from '@/store/orchestrator';
import { FakeTransport, tick } from './fakeTransport';

const summary = (sessionId: string): SessionSummary => ({
  sessionId,
  title: sessionId,
  createdAt: 1,
  updatedAt: 1,
  projectFolder: '/work/app',
  model: null,
});

const s1 = summary('s1');
const s3 = summary('s3');
let listed: SessionSummary[] = [s1, s3];
/** What the next `session.messages` returns. */
let history: HistoryMessage[] = [];

const t = new FakeTransport();

/** The steps the core has not answered yet; `step()` releases the oldest one. */
const waiting: Array<() => void> = [];
function gate(): Promise<void> {
  return new Promise<void>((resolve) => waiting.push(() => resolve()));
}
/** Let the oldest pending core call finish, then let the store react. */
async function step(): Promise<void> {
  const release = waiting.shift();
  if (!release) throw new Error('no core call is waiting');
  release();
  for (let i = 0; i < 10; i++) await tick();
}

t.handlers['session.list'] = () => ({ sessions: listed });
t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
t.handlers['session.resume'] = async (p: { sessionId: string }): Promise<SessionResumeResult> => {
  await gate();
  return { sessionId: p.sessionId, session: summary(p.sessionId), messageCount: 0, lastSeq: 0 };
};
t.handlers['session.messages'] = async () => {
  await gate();
  return { messages: history };
};
t.handlers['session.delete'] = (p: { sessionId: string }) => {
  listed = listed.filter((s) => s.sessionId !== p.sessionId);
  return { deleted: true };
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

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  for (let i = 0; i < 5; i++) await tick();
});

it('does not send a message while the open session is still loading', async () => {
  const loading = openSession('s1');
  for (let i = 0; i < 5; i++) await tick();
  expect(useApp.getState().currentId).toBe('s1');
  expect(currentChat()).toBeNull();

  const sends = t.callsOf('turn.send').length;
  await submit('hi');
  expect(t.callsOf('turn.send')).toHaveLength(sends);
  expect(t.callsOf('session.create')).toHaveLength(0);
  expect(currentChat()).toBeNull();

  history = [{ role: 'user', content: 'earlier' }];
  await step(); // session.resume
  await step(); // session.messages
  await loading;
  expect(currentChat()?.blocks).toEqual([{ kind: 'user', text: 'earlier' }]);
});

it('a session deleted while it loads does not come back', async () => {
  const loading = openSession('s3');
  for (let i = 0; i < 5; i++) await tick();
  expect(t.callsOf('session.resume').at(-1)?.params).toEqual({ sessionId: 's3' });

  expect(await deleteSession('s3')).toBe(true);
  expect(useApp.getState().currentId).toBeNull();

  // The load finishes after the deletion: its result must not re-add the session.
  await step(); // session.resume
  await step(); // session.messages: the stale result is dropped
  await loading;

  expect(useApp.getState().chats.s3).toBeUndefined();
  expect(useOrchestratorStore.getState().sessions.s3).toBeUndefined();
  expect(useApp.getState().sessions.map((s) => s.sessionId)).toEqual(['s1']);
});
