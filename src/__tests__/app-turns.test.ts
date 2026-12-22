/**
 * What happens around a running turn: Stop before the first token, messages typed meanwhile,
 * turns the core starts itself, and a provider changed in the CLI.
 */
import type { Host } from '@/core/host';
import type { SessionSummary } from '@/core/protocol';
import { boot, cancel, currentChat, flushEvents, retry, submit, takeBack, takeReturned, useApp } from '@/store/app';
import { ev, FakeTransport, tick } from './fakeTransport';

const session: SessionSummary = {
  sessionId: 's1',
  title: null,
  createdAt: 1,
  updatedAt: 1,
  projectFolder: '/work/app',
  model: null,
};

let providerId = 'openai';
/** Holds back `context --prompt`, the step before `turn.send`. */
let contextGate: Promise<void> | null = null;

const t = new FakeTransport();
t.handlers['session.list'] = () => ({ sessions: [session] });
t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
t.handlers['session.create'] = () => ({ sessionId: 's1', session });

const host: Host = {
  transport: t,
  async cli(args) {
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: providerId, style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'context') await contextGate;
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: {} }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') return { ok: true, stdout: '[]', stderr: '' };
    return { ok: true, stdout: '', stderr: '' };
  },
  pickFolder: async () => null,
  confirm: async () => true,
  installPlugin: async () => ({ installed: false, message: '' }),
};

let seq = 0;
let turns = 0;
let running = '';
const settle = async () => {
  for (let i = 0; i < 20; i++) await tick();
  flushEvents();
};
const emit = (body: Record<string, unknown>, turnId: string | null = running) => t.emit(ev(++seq, body, turnId, 's1'));
const complete = async () => {
  emit({ type: 'turn_complete' });
  await settle();
};
const sends = () => t.callsOf('turn.send').map((c) => c.params.text as string);
const busyError = () => {
  throw { code: -32001, message: 'session s1 already has a running turn' };
};
/** A turn starts and stays silent until the test says otherwise. */
const silentTurn = () => {
  running = `t${++turns}`;
  return { turnId: running };
};

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await settle();
});

beforeEach(async () => {
  t.handlers['turn.send'] = silentTurn;
  t.calls.length = 0;
});

it('Stop before the first event of a later turn does not name the previous turn', async () => {
  void submit('one');
  await settle();
  await complete();
  void submit('two');
  await settle();
  await cancel();
  expect(t.callsOf('turn.cancel').at(-1)!.params.turnId).toBe(running);
  await complete();
});

it('Stop before turn.send keeps the message from being sent and hands it back', async () => {
  let open!: () => void;
  contextGate = new Promise<void>((r) => (open = r));
  const done = submit('never mind');
  await settle();
  await cancel();
  open();
  contextGate = null;
  await done;
  expect(sends()).toEqual([]);
  expect(currentChat()!.busy).toBe(false);
  expect(takeReturned()).toBe('never mind');
});

it('messages typed during a turn are queued, can be taken back, and are sent when it ends', async () => {
  void submit('work');
  await settle();
  await submit('also a');
  await submit('not this');
  await submit('and b');
  takeBack(1);
  expect(takeReturned()).toBe('not this');
  expect(currentChat()!.queued.map((q) => q.text)).toEqual(['also a', 'and b']);
  await complete();
  expect(sends()).toEqual(['work', 'also a\n\nand b']);
  expect(currentChat()!.queued).toEqual([]);
  await complete();
});

it('Stop hands queued messages back instead of sending them', async () => {
  void submit('work');
  await settle();
  await submit('later');
  await cancel();
  await complete();
  expect(sends()).toEqual(['work']);
  expect(takeReturned()).toBe('later');
});

it('a turn the core starts is busy, can be stopped, and the queue follows it', async () => {
  emit({ type: 'text_delta', content: 'results are in' }, 'auto1');
  flushEvents();
  expect(currentChat()!.busy).toBe(true);
  await submit('thanks');
  await cancel();
  expect(t.callsOf('turn.cancel').at(-1)!.params.turnId).toBe('auto1');
  takeReturned();
  await submit('thanks');
  emit({ type: 'turn_complete' }, 'auto1');
  await settle();
  expect(sends()).toEqual(['thanks']);
  await complete();
});

it('a send refused because the core is busy is queued, not shown, and the goal does not spin', async () => {
  t.handlers['turn.send'] = busyError;
  await submit('/goal tests pass');
  const chat = currentChat()!;
  expect(sends()).toHaveLength(1);
  expect(chat.blocks.some((b) => b.kind === 'user' && b.text === '/goal tests pass')).toBe(false);
  expect(chat.blocks.some((b) => b.kind === 'error')).toBe(false);
  expect(chat.goal).toBeNull();
  expect(chat.queued.map((q) => q.text)).toEqual(['/goal tests pass']);
  takeBack(0);
  takeReturned();
});

it('a goal waits for the turn the core started and goes on when it ends', async () => {
  void submit('/goal tests pass');
  await settle();
  // The first goal turn ends while the core is already running a continuation.
  t.handlers['turn.send'] = busyError;
  await complete();
  expect(currentChat()!.goal).toEqual({ condition: 'tests pass', turns: 1 });
  t.handlers['turn.send'] = silentTurn;
  emit({ type: 'text_delta', content: 'GOAL NOT MET: one left' }, 'auto2');
  emit({ type: 'turn_complete' }, 'auto2');
  await settle();
  expect(sends()).toHaveLength(3);
  expect(sends()[2]).toContain('one left');
  expect(currentChat()!.goal).toEqual({ condition: 'tests pass', turns: 2 });
  await cancel();
  await complete();
});

it('any other refusal hands the text back', async () => {
  t.handlers['turn.send'] = () => {
    throw new Error('no such model');
  };
  await submit('hello');
  const chat = currentChat()!;
  expect(chat.busy).toBe(false);
  expect(chat.blocks.at(-1)).toEqual({ kind: 'error', text: 'no such model' });
  expect(chat.blocks.some((b) => b.kind === 'user' && b.text === 'hello')).toBe(false);
  expect(takeReturned()).toBe('hello');
});

it('reloading keeps a picked model for the same provider and drops it for a new one', async () => {
  useApp.setState({ model: 'picked' });
  await retry();
  await settle();
  expect(useApp.getState().model).toBe('picked');
  providerId = 'anthropic';
  await retry();
  await settle();
  expect(useApp.getState().model).toBeNull();
});
