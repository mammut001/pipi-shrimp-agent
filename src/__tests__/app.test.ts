/**
 * The app store against a fake core: what reaches the core for each user action, and what the
 * transcript shows. The same flows were run against the real `pipishrimp serve` in a browser.
 */
import type { Host } from '@/core/host';
import { boot, currentChat, deleteSession, flushEvents, submit, useApp } from '@/store/app';
import { useOrchestratorStore } from '@/store/orchestrator';
import { FakeTransport, tick } from './fakeTransport';

const cliCalls: Array<{ args: string[]; cwd?: string }> = [];
let confirmAnswer = true;
/** What the shell's install dialog answers, and the installs it was asked for. */
let installAnswer = true;
const installs: string[] = [];
const installed = new Set<string>();
const t = new FakeTransport();
const host: Host = {
  transport: t,
  async cli(args, cwd) {
    cliCalls.push({ args, cwd });
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: 'openai', style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'context' && args[1] === '--prompt') return { ok: true, stdout: '<project-context>X</project-context>', stderr: '' };
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: { m1: { in: 1, out: 2 } } }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') {
      return { ok: true, stdout: JSON.stringify([{ name: 'browse', plugin: 'browser', description: 'Use the browser', argumentHint: '<task>' }]), stderr: '' };
    }
    if (args[0] === 'plugin' && args[1] === 'expand') {
      return args[2].startsWith('/browse ')
        ? { ok: true, stdout: JSON.stringify({ prompt: `Use the browser tools to do this: ${args[2].slice(8)}`, notice: 'command: /browse (plugin browser)' }), stderr: '' }
        : args[2].startsWith('/chrome') && installed.has('chrome')
          ? { ok: true, stdout: JSON.stringify({ prompt: `In my Chrome: ${args[2].slice(8)}`, notice: 'command: /chrome (plugin chrome)' }), stderr: '' }
          : args[2].startsWith('/chrome')
            ? {
                ok: false,
                stdout: JSON.stringify({ hint: 'hint: /chrome is provided by the "chrome" plugin: pipishrimp plugin install chrome', plugin: 'chrome' }),
                stderr: '',
              }
            : { ok: false, stdout: '', stderr: '' };
    }
    return { ok: true, stdout: 'ok', stderr: '' };
  },
  pickFolder: async () => '/work/app',
  confirm: async () => confirmAnswer,
  async installPlugin(name) {
    installs.push(name);
    if (!installAnswer) return { installed: false, message: 'cancelled; nothing was installed' };
    installed.add(name);
    return { installed: true, message: `installed ${name} 1.0.0 -> /data/plugins/${name}/1.0.0` };
  },
};

let seq = 0;
const created: unknown[] = [];
/** The fake core answers every turn with `reply` (one text delta) and completes it. */
function replyWith(reply: (text: string) => string) {
  t.handlers['turn.send'] = (p: { sessionId: string; text: string }) => {
    const turnId = `t${++seq}`;
    setTimeout(() => {
      t.emit({ sessionId: p.sessionId, turnId, seq: ++seq, type: 'text_delta', content: reply(p.text) });
      t.emit({ sessionId: p.sessionId, turnId, seq: ++seq, type: 'turn_complete', tokenUsage: { inputTokens: 1000, outputTokens: 10 } });
    }, 0);
    return { turnId };
  };
}

const settle = async () => {
  for (let i = 0; i < 5; i++) await tick();
  flushEvents();
};

beforeAll(async () => {
  t.handlers['session.list'] = () => ({ sessions: created });
  t.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });
  t.handlers['session.create'] = (p: { projectFolder?: string }) => {
    const session = { sessionId: 's1', title: null, createdAt: 1, updatedAt: 1, projectFolder: p?.projectFolder ?? null, model: null };
    created.push(session);
    return { sessionId: 's1', session };
  };
  t.handlers['session.delete'] = () => {
    created.length = 0;
    return { deleted: true };
  };
  replyWith(() => 'hello');
  localStorage.setItem('pipishrimp.lastFolder', '/work/app');
  await boot({ host });
  await settle();
});

it('boots with the CLI provider and opens a draft in the last folder', () => {
  const s = useApp.getState();
  expect(s.phase).toBe('ready');
  expect(s.provider).toEqual({ id: 'openai', style: 'openai', model: 'm1', baseUrl: null });
  expect(JSON.stringify(s)).not.toContain('sk-test');
  expect(t.callsOf('config.set')[0].params).toMatchObject({ key: 'provider', value: { apiKey: 'sk-test' } });
  expect(s.draft?.folder).toBe('/work/app');
  expect(t.callsOf('session.create')).toHaveLength(0);
});

it('the first message creates the session and sends the CLI context prompt', async () => {
  await submit('hi');
  await settle();
  expect(t.callsOf('session.create')[0].params).toEqual({ projectFolder: '/work/app' });
  const send = t.callsOf('turn.send')[0].params;
  expect(send).toMatchObject({ sessionId: 's1', text: 'hi', permissionMode: 'allow-all', systemPrompt: '<project-context>X</project-context>' });
  expect(cliCalls).toContainEqual({ args: ['context', '--prompt'], cwd: '/work/app' });
  const chat = currentChat()!;
  expect(chat.blocks).toEqual([
    { kind: 'user', text: 'hi' },
    { kind: 'assistant', text: 'hello' },
  ]);
  expect(chat.usage.input).toBe(1000);
});

it('/goal loops until the agent reports GOAL MET', async () => {
  replyWith((text) => (text.startsWith('Work until') ? 'GOAL NOT MET: one red' : 'GOAL MET'));
  const before = t.callsOf('turn.send').length;
  await submit('/goal tests pass');
  await settle();
  await settle();
  const sends = t.callsOf('turn.send').slice(before);
  expect(sends).toHaveLength(2);
  expect(sends[1].params.text).toContain('Status you reported: one red');
  const chat = currentChat()!;
  expect(chat.goal).toBeNull();
  expect(chat.blocks[chat.blocks.length - 1]).toEqual({ kind: 'notice', text: 'goal met after 2 turn(s) ✓' });
});

it('/usage reports tokens and the estimated cost', async () => {
  await submit('/usage');
  const last = currentChat()!.blocks.at(-1)!;
  expect(last.kind).toBe('notice');
  expect(last.kind === 'notice' && last.text).toMatch(/input\s+3\.0k tokens[\s\S]*cost\s+~\$0\.0031/);
});

it('/model switches and saves the default through the CLI', async () => {
  await submit('/model m2');
  expect(cliCalls).toContainEqual({ args: ['config', 'set', 'model', 'm2'], cwd: undefined });
  expect(useApp.getState().model).toBe('m2');
  replyWith(() => 'ok');
  await submit('next');
  await settle();
  expect(t.callsOf('turn.send').at(-1)!.params.model).toBe('m2');
});

it('/orchestrate turns the shared config on and opens the agents panel', async () => {
  await submit('/orchestrate');
  expect(t.callsOf('config.set').at(-1)!.params).toEqual({ key: 'orchestrator', value: { enabled: true } });
  expect(useOrchestratorStore.getState().orchestratorConfig?.enabled).toBe(true);
  expect(useApp.getState().agentsOpen).toBe(true);
});

it('unknown commands say so instead of reaching the model', async () => {
  const before = t.callsOf('turn.send').length;
  await submit('/frobnicate');
  expect(t.callsOf('turn.send')).toHaveLength(before);
  expect(currentChat()!.blocks.at(-1)).toEqual({ kind: 'notice', text: 'unknown command /frobnicate (try /help)' });
});

it('plugin commands are listed, expanded by the CLI in the chat folder and sent', async () => {
  expect(useApp.getState().pluginCommands.map((c) => c.name)).toEqual(['browse']);
  // Listed in the chat's folder: a project's own .pipishrimp/commands belong to it.
  expect(cliCalls).toContainEqual({ args: ['plugin', 'commands'], cwd: '/work/app' });
  await submit('/browse open example.com');
  await settle();
  expect(cliCalls).toContainEqual({ args: ['plugin', 'expand', '/browse open example.com'], cwd: '/work/app' });
  const send = t.callsOf('turn.send').at(-1)!.params;
  expect(send.text).toBe('Use the browser tools to do this: open example.com');
  expect(currentChat()!.blocks.some((b) => b.kind === 'user' && b.text === '/browse open example.com')).toBe(true);
});

it('an unknown command that a plugin provides offers to install it, like the TUI', async () => {
  const texts = () => currentChat()!.blocks.map((b) => ('text' in b ? b.text : ''));
  // "no" to the first question: nothing is fetched, the hint says how to install it later.
  confirmAnswer = false;
  await submit('/chrome check my inbox');
  await settle();
  confirmAnswer = true;
  expect(installs).toEqual([]);
  expect(currentChat()!.blocks.at(-1)).toEqual({
    kind: 'notice',
    text: 'unknown command /chrome. hint: /chrome is provided by the "chrome" plugin: pipishrimp plugin install chrome',
  });
  // "yes", then Cancel on the shell's summary dialog: nothing installed, no turn.
  installAnswer = false;
  const turns = t.callsOf('turn.send').length;
  await submit('/chrome check my inbox');
  await settle();
  installAnswer = true;
  expect(installs).toEqual(['chrome']);
  expect(texts().slice(-2)).toEqual(['fetching the "chrome" plugin…', 'cancelled; nothing was installed']);
  expect(t.callsOf('turn.send')).toHaveLength(turns);
  // Both yes: installed, the command list reloads and the command runs.
  const lists = cliCalls.filter((c) => c.args[1] === 'commands').length;
  await submit('/chrome check my inbox');
  await settle();
  expect(installs).toEqual(['chrome', 'chrome']);
  expect(texts()).toContain('installed chrome 1.0.0 -> /data/plugins/chrome/1.0.0');
  expect(cliCalls.filter((c) => c.args[1] === 'commands').length).toBe(lists + 1);
  expect(t.callsOf('turn.send').at(-1)!.params).toMatchObject({ text: 'In my Chrome: check my inbox' });
});

it('deleting asks first and leaves a draft in the same folder', async () => {
  confirmAnswer = false;
  expect(await deleteSession('s1')).toBe(false);
  expect(t.callsOf('session.delete')).toHaveLength(0);
  confirmAnswer = true;
  expect(await deleteSession('s1')).toBe(true);
  expect(useApp.getState().currentId).toBeNull();
  expect(useApp.getState().draft?.folder).toBe('/work/app');
  expect(useApp.getState().sessions).toEqual([]);
});
