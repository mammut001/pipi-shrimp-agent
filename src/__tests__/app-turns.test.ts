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

/** Holds `context --prompt` until the returned function is called. */
const holdContext = () => {
  let open!: () => void;
  contextGate = new Promise<void>((r) => (open = r));
  return () => {
    contextGate = null;
    open();
  };
};

it('a session locked by another process is refused with the reason, not queued', async () => {
  const message = 'session s1 is running in another pipishrimp process';
  t.handlers['turn.send'] = () => {
    throw { code: -32001, message };
  };
  await submit('fix the test');
  const chat = currentChat()!;
  expect(chat.queued).toEqual([]);
  expect(chat.blocks.at(-1)).toEqual({ kind: 'error', text: message });
  expect(takeReturned()).toBe('fix the test');
});

it('the verdict of a turn that began while the goal step was being refused is read', async () => {
  void submit('/goal tests pass');
  await settle();
  const open = holdContext();
  await complete();
  emit({ type: 'status_update', message: '1 agent result(s) delivered' }, 'auto3');
  flushEvents();
  t.handlers['turn.send'] = busyError;
  open();
  await settle();
  t.handlers['turn.send'] = silentTurn;
  emit({ type: 'text_delta', content: 'GOAL MET' }, 'auto3');
  emit({ type: 'turn_complete' }, 'auto3');
  await settle();
  expect(currentChat()!.goal).toBeNull();
  expect(sends()).toHaveLength(2);
});

it('a message typed after Stop, before turn.send, is sent', async () => {
  const open = holdContext();
  const done = submit('A');
  await settle();
  await cancel();
  await submit('B');
  open();
  // `done` now also waits for the turn of B.
  await settle();
  expect(sends()).toEqual(['B']);
  expect(takeReturned()).toBe('A');
  await complete();
  await done;
});

it('a message stopped while turn.send is refused as busy is handed back, not queued', async () => {
  let refuse!: () => void;
  const gate = new Promise<void>((r) => (refuse = r));
  t.handlers['turn.send'] = async () => {
    await gate;
    busyError();
  };
  const done = submit('delete the old module');
  await settle();
  await cancel();
  refuse();
  await done;
  expect(currentChat()!.queued).toEqual([]);
  expect(currentChat()!.busy).toBe(false);
  expect(takeReturned()).toBe('delete the old module');
});

it('a goal step refused because of /compact is retried after it', async () => {
  let compacted!: () => void;
  const gate = new Promise<void>((r) => (compacted = r));
  t.handlers['session.compact'] = async () => {
    await gate;
    return { compacted: false, reason: 'short' };
  };
  void submit('/goal tests pass');
  await settle();
  const open = holdContext();
  await complete();
  const compact = submit('/compact');
  await settle();
  t.handlers['turn.send'] = busyError;
  open();
  await settle();
  t.handlers['turn.send'] = silentTurn;
  compacted();
  await compact;
  await settle();
  expect(sends()).toHaveLength(3);
  expect(currentChat()!.goal).toEqual({ condition: 'tests pass', turns: 2 });
  await cancel();
  await complete();
});

it('the queue follows a core-started turn while the window gets no frames', async () => {
  const g = globalThis as { requestAnimationFrame?: unknown };
  g.requestAnimationFrame = () => 0;
  try {
    emit({ type: 'text_delta', content: 'working' }, 'auto4');
    flushEvents();
    await submit('next');
    emit({ type: 'turn_complete' }, 'auto4');
    for (let i = 0; i < 20; i++) await tick();
    expect(sends()).toEqual(['next']);
  } finally {
    delete g.requestAnimationFrame;
    flushEvents();
  }
  await complete();
});

it('a core-started turn lost with the core ends, and the queue comes back', async () => {
  t.handlers['events.replay'] = () => ({ events: [], truncated: false });
  t.handlers['session.resume'] = () => ({ sessionId: 's1', session, messageCount: 0, lastSeq: 0 });
  emit({ type: 'text_delta', content: 'working' }, 'auto5');
  flushEvents();
  await submit('after that');
  t.exit({ code: 1 });
  await new Promise((r) => setTimeout(r, 400));
  await settle();
  const chat = currentChat()!;
  expect(chat.busy).toBe(false);
  expect(chat.blocks.at(-1)).toMatchObject({ kind: 'error' });
  expect(takeReturned()).toBe('after that');
});

it('a turn names the configured default, so an old session does not run its stored model', async () => {
  expect(useApp.getState().model).toBeNull();
  void submit('which model');
  await settle();
  expect(t.callsOf('turn.send').at(-1)!.params.model).toBe('m1');
  await complete();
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
