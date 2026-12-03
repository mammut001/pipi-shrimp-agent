import { CoreClient } from '../CoreClient';
import {
  coreIneligibleReason,
  runHeadlessAgentTurnViaCore,
  shouldRunHeadlessViaCore,
  type CoreAgentRunnerDeps,
} from '../coreAgentRunner';
import { resetCoreChatState } from '../coreChatRuntime';
import { shouldUseCliCore } from '../cliCoreSeam';
import { rewriteAutoResearchToolArguments } from '@/services/autoresearch/experimentPathRewrite';
import { buildAutoResearchToolCatalog } from '@/services/autoresearch/toolCatalog';
import type { HeadlessAgentRunnerInput } from '@/services/headless/agentRunner';
import { ev, FakeTransport } from './fakeTransport';

jest.mock('../cliCoreSeam', () => ({
  getSharedCoreClient: jest.fn(),
  readActiveProviderConfig: jest.fn(() => null),
  requestPermissionViaModal: jest.fn(async () => 'deny'),
  shouldUseCliCore: jest.fn(() => true),
}));

type Body = Record<string, unknown>;
let seq = 0;
let reqId = 0;

const EXP = '/exp';
const ITER = '/iter';
const CODE = '/iter/code';

function setup() {
  resetCoreChatState();
  seq = 0;
  reqId = 0;
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0, maxReconnectAttempts: 1 });
  const deps: Partial<CoreAgentRunnerDeps> = {
    getClient: async () => client,
    getGlobalProvider: () => null,
    requestPermission: async () => 'allow_once',
    getApiConfigs: () => [],
    getMaxToolRounds: () => 7,
    now: () => Date.now(),
  };
  return { t, deps };
}

const tick = () => new Promise<void>((r) => setTimeout(r, 0));

/**
 * A stand-in for the core's behaviour on a gated turn: announce the call,
 * ask the client over `tool.gate`, then report the tool result the way the
 * core does (allow -> executed result, deny -> `tool_disabled` JSON).
 */
function scriptGatedTurn(
  t: FakeTransport,
  calls: Array<{ id: string; name: string; arguments: string }>,
  opts: { gateBeforeEvent?: boolean; finalText?: string } = {},
) {
  t.handlers['turn.send'] = () => {
    void (async () => {
      await tick();
      for (const c of calls) {
        const announce = () => t.emit(ev(++seq, { type: 'tool_call', tool: c }, 't1'));
        if (!opts.gateBeforeEvent) announce();
        const id = `gate-${++reqId}`;
        t.coreRequest({
          id,
          method: 'tool.gate',
          params: {
            sessionId: 'core-s1', turnId: 't1', toolCallId: c.id, tool: c.name,
            arguments: JSON.parse(c.arguments), requestId: id,
          },
        });
        while (!t.responses.find((r) => r.id === id)) await tick();
        if (opts.gateBeforeEvent) announce();
        const outcome = t.responses.find((r) => r.id === id)!.outcome as { result: any };
        const gate = outcome.result;
        const content = gate.allow
          ? `ran ${c.name} ${JSON.stringify(gate.arguments ?? JSON.parse(c.arguments))}`
          : JSON.stringify({
            error: true, error_kind: 'tool_disabled', tool: c.name,
            message: gate.reason, cause: gate.cause ?? gate.reason,
          });
        t.emit(ev(++seq, { type: 'tool_result', id: c.id, content, isError: !gate.allow }, 't1'));
      }
      t.emit(ev(++seq, { type: 'text_delta', content: opts.finalText ?? 'done' }, 't1'));
      t.emit(ev(++seq, { type: 'turn_complete' }, 't1'));
    })();
    return { turnId: 't1' };
  };
}

const agentConfig = {
  configId: 'cfg-a', name: 'A', provider: 'openai-compatible', providerLabel: 'x', apiKey: 'sk',
  hasApiKey: true, hasBaseUrl: true, model: 'gpt-x', baseUrl: 'https://api.example.com/v1', apiFormat: 'openai',
} as any;

const catalog = buildAutoResearchToolCatalog({ mode: 'local' } as any);

/** The real chatAdapter shape: full local catalog, path rewrite (function + declarative), lane gate. */
function realInput(over: Partial<HeadlessAgentRunnerInput> = {}): HeadlessAgentRunnerInput {
  return {
    sessionId: 'autoresearch-1',
    initialMessages: [{ role: 'user', content: 'iterate' }],
    systemPrompt: 'research',
    workDir: ITER,
    agentConfig,
    allowedTools: catalog,
    toolExecutionSource: 'autoresearch_phase',
    permissionMode: 'bypass',
    executionMode: 'bypass',
    rewriteToolArguments: (args) =>
      rewriteAutoResearchToolArguments(args, { experimentDir: EXP, codeDir: CODE, iterDir: ITER }),
    pathRewrites: [{ from: EXP, to: CODE, except: [`${EXP}/runs`, ITER] }],
    allowToolExecution: () => ({ allowed: true }),
    ...over,
  };
}

describe('autoresearch iteration turn via core: gate + rewrite', () => {
  it('success: routes the real shape, declares rewrites + gate, hooks see rewritten args once', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [
      { id: 'c1', name: 'get_current_workspace', arguments: '{}' },
      { id: 'c2', name: 'read_file', arguments: JSON.stringify({ path: `${EXP}/train.py` }) },
    ]);
    const gateSeen: string[] = [];
    const hookCalls: Array<{ name: string; arguments: string }> = [];
    const results: string[] = [];
    const input = realInput({
      allowToolExecution: (c) => { gateSeen.push(`${c.name}:${c.arguments}`); return { allowed: true }; },
      onToolCall: (c) => { hookCalls.push({ name: c.name, arguments: c.arguments }); },
      onToolResult: (r) => { results.push(r.result); },
    });
    expect(shouldRunHeadlessViaCore(input)).toBe(true);
    const res = await runHeadlessAgentTurnViaCore(input, deps);
    expect(res.finalText).toBe('done');

    const send = t.callsOf('turn.send')[0].params;
    expect(send).toMatchObject({
      toolGate: true,
      permissionMode: 'allow-all',
      executionMode: 'bypass',
      allowedTools: catalog,
      pathRewrites: [{ from: EXP, to: CODE, except: [`${EXP}/runs`, ITER] }],
    });
    expect(send.allowedTools).toContain('get_current_workspace');
    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: ITER });
    expect(t.callsOf('initialize')[0].params.capabilities).toContain('tool_gate');

    // The hook ran exactly once per call, with the legacy-rewritten arguments.
    expect(hookCalls.map((c) => c.name)).toEqual(['get_current_workspace', 'read_file']);
    expect(JSON.parse(hookCalls[1].arguments)).toEqual({ path: `${CODE}/train.py` });
    // The lane gate saw the rewritten arguments too.
    expect(gateSeen[1]).toBe(`read_file:${JSON.stringify({ path: `${CODE}/train.py` })}`);
    expect(results).toHaveLength(2);
  });

  it('gate deny: the model-visible result is the legacy tool_disabled JSON, and it reaches onToolResult', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [{ id: 'c1', name: 'execute_command', arguments: '{"command":"python train.py"}' }]);
    const results: string[] = [];
    await runHeadlessAgentTurnViaCore(
      realInput({
        allowToolExecution: () => ({ allowed: false, reason: 'Tool lane transition EDIT_CODE -> RUN_EXPERIMENT is not allowed in the same iteration.' }),
        onToolResult: (r) => { results.push(r.result); },
      }),
      deps,
    );
    expect(JSON.parse(results[0])).toEqual({
      error: true,
      error_kind: 'tool_disabled',
      tool: 'execute_command',
      message: 'Tool lane transition EDIT_CODE -> RUN_EXPERIMENT is not allowed in the same iteration.',
      cause: 'Tool lane transition EDIT_CODE -> RUN_EXPERIMENT is not allowed in the same iteration.',
    });
    const answer = t.responses[0].outcome as { result: any };
    expect(answer.result.allow).toBe(false);
  });

  it('a tool outside allowedTools is denied with the legacy AutoResearch message (after the gate ran)', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [{ id: 'c1', name: 'list_files', arguments: '{"path":"."}' }]);
    const gateCalls: string[] = [];
    await runHeadlessAgentTurnViaCore(
      realInput({
        allowedTools: ['execute_command', 'read_file'],
        allowToolExecution: (c) => { gateCalls.push(c.name); return { allowed: true }; },
      }),
      deps,
    );
    expect(gateCalls).toEqual(['list_files']);
    const answer = (t.responses[0].outcome as { result: any }).result;
    expect(answer).toEqual({
      allow: false,
      reason: 'Tool "list_files" is disabled for this AutoResearch run. Allowed tools: execute_command, read_file',
      cause: 'Allowed tools: execute_command, read_file',
    });
  });

  it('the full legacy rewrite (dot binding, embedded command, cwd default) travels back as replacement arguments', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [
      { id: 'c1', name: 'read_file', arguments: '{"path":"."}' },
      { id: 'c2', name: 'execute_command', arguments: '{"command":"python3 run_experiment.py"}' },
      { id: 'c3', name: 'read_file', arguments: JSON.stringify({ path: `${CODE}/ok.py` }) },
    ]);
    await runHeadlessAgentTurnViaCore(realInput(), deps);
    const [a, b, c] = t.responses.map((r) => (r.outcome as { result: any }).result);
    expect(a).toEqual({ allow: true, arguments: { path: CODE } });
    expect(b).toEqual({ allow: true, arguments: { command: 'python3 run_experiment.py', cwd: CODE } });
    expect(c).toEqual({ allow: true }); // already in place: nothing to replace
  });

  it('runs the hook before the gate even when the gate request overtakes the tool_call event', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [{ id: 'c1', name: 'execute_command', arguments: '{"command":"ls"}' }], { gateBeforeEvent: true });
    const order: string[] = [];
    await runHeadlessAgentTurnViaCore(
      realInput({
        onToolCall: async () => { await tick(); order.push('hook'); },
        allowToolExecution: () => { order.push('gate'); return { allowed: true }; },
      }),
      deps,
    );
    expect(order).toEqual(['hook', 'gate']);
  });

  it('fails closed: a throwing lane gate denies the call instead of allowing it', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [{ id: 'c1', name: 'execute_command', arguments: '{"command":"ls"}' }]);
    const results: string[] = [];
    await runHeadlessAgentTurnViaCore(
      realInput({
        allowToolExecution: () => { throw new Error('store exploded'); },
        onToolResult: (r) => { results.push(r.result); },
      }),
      deps,
    );
    const answer = (t.responses[0].outcome as { result: any }).result;
    expect(answer.allow).toBe(false);
    expect(answer.reason).toMatch(/store exploded/);
    expect(JSON.parse(results[0]).error_kind).toBe('tool_disabled');
  });

  it('fails closed: with no handler registered (turn over / other session) the gate denies', async () => {
    const { t, deps } = setup();
    scriptGatedTurn(t, [{ id: 'c1', name: 'execute_command', arguments: '{"command":"ls"}' }]);
    await runHeadlessAgentTurnViaCore(realInput(), deps);
    // The handler was removed when the run ended: a late request is refused.
    t.coreRequest({
      id: 'late-1',
      method: 'tool.gate',
      params: { sessionId: 'core-s1', turnId: 't1', toolCallId: 'x', tool: 'write_file', arguments: {}, requestId: 'late-1' },
    });
    t.coreRequest({
      id: 'late-2',
      method: 'tool.gate',
      params: { sessionId: 'unknown', turnId: 't1', toolCallId: 'x', tool: 'write_file', arguments: {}, requestId: 'late-2' },
    });
    await tick(); await tick();
    for (const id of ['late-1', 'late-2']) {
      const r = t.responses.find((x) => x.id === id)!.outcome as { result: any };
      expect(r.result.allow).toBe(false);
      expect(r.result.reason).toMatch(/refused/);
    }
  });

  it('a turn without lane gate or rewrite function does not ask for a gate', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      setTimeout(() => {
        t.emit(ev(++seq, { type: 'text_delta', content: 'x' }, 't1'));
        t.emit(ev(++seq, { type: 'turn_complete' }, 't1'));
      }, 0);
      return { turnId: 't1' };
    };
    await runHeadlessAgentTurnViaCore(
      realInput({ allowToolExecution: undefined, rewriteToolArguments: undefined, pathRewrites: undefined }),
      deps,
    );
    expect(t.callsOf('turn.send')[0].params.toolGate).toBeUndefined();
    expect(t.callsOf('turn.send')[0].params.pathRewrites).toBeUndefined();
  });

  it('cancel: aborting a gated run cancels the core turn and throws AbortError', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      setTimeout(() => t.emit(ev(++seq, { type: 'text_delta', content: 'x' })), 0);
      return { turnId: 't1' };
    };
    const ac = new AbortController();
    const err = await runHeadlessAgentTurnViaCore(
      realInput({ signal: ac.signal, onTextDelta: () => ac.abort() }),
      deps,
    ).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
  });

  it('crash mid-run: core exit with failed reconnect rejects (gate unregistered)', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      setTimeout(() => t.emit(ev(++seq, { type: 'text_delta', content: 'partial' }, 't1')), 0);
      return { turnId: 't1' };
    };
    const err = await runHeadlessAgentTurnViaCore(
      realInput({ onTextDelta: () => { t.failStarts = 5; t.exit({ code: 137, reason: 'killed' }); } }),
      deps,
    ).catch((e) => e);
    expect(err.message).toMatch(/core exited \(code 137: killed\); reconnect failed/);
    t.coreRequest({
      id: 'after-crash',
      method: 'tool.gate',
      params: { sessionId: 'core-s1', turnId: 't1', toolCallId: 'x', tool: 'execute_command', arguments: {}, requestId: 'after-crash' },
    });
    await tick(); await tick();
    expect((t.responses.find((r) => r.id === 'after-crash')!.outcome as any).result.allow).toBe(false);
  });

  it('falls back to legacy: core disabled, SSH mode, or non-bypass permission', () => {
    (shouldUseCliCore as jest.Mock).mockReturnValueOnce(false);
    expect(shouldRunHeadlessViaCore(realInput())).toBe(false);
    const ssh = realInput({ allowedTools: buildAutoResearchToolCatalog({ mode: 'ssh' } as any) });
    expect(coreIneligibleReason(ssh)).toMatch(/ssh_exec/);
    expect(coreIneligibleReason(realInput({ permissionMode: 'standard' }))).toMatch(/bypass/);
  });
});
