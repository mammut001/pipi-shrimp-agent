import { CoreClient } from '../CoreClient';
import {
  agentConfigToProvider,
  buildTurnText,
  coreIneligibleReason,
  mapPermissionMode,
  runHeadlessAgentTurnViaCore,
  type CoreAgentRunnerDeps,
} from '../coreAgentRunner';
import { resetCoreChatState } from '../coreChatRuntime';
import { CompletionRejectedError } from '@/services/completion/errors';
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

function setup(over: Partial<CoreAgentRunnerDeps> = {}, clientOpts = {}) {
  resetCoreChatState();
  seq = 0;
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0, maxReconnectAttempts: 1, ...clientOpts });
  const deps: Partial<CoreAgentRunnerDeps> = {
    getClient: async () => client,
    getGlobalProvider: () => null,
    requestPermission: async () => 'allow_once',
    getApiConfigs: () => [],
    getMaxToolRounds: () => 7,
    now: () => Date.now(),
    ...over,
  };
  return { t, client, deps };
}

/** Each turn.send answers `{turnId}` and then emits that turn's scripted events. */
function scriptTurns(t: FakeTransport, turns: Body[][]) {
  let n = 0;
  t.handlers['turn.send'] = () => {
    const events = turns[n++] ?? [{ type: 'turn_complete' }];
    setTimeout(() => events.forEach((b) => t.emit(ev(++seq, b, 't1'))), 0);
    return { turnId: 't1' };
  };
}

const agentConfig = {
  configId: 'cfg-a',
  name: 'A',
  provider: 'openai-compatible',
  providerLabel: 'x',
  apiKey: 'sk-agent',
  hasApiKey: true,
  hasBaseUrl: true,
  model: 'gpt-x',
  baseUrl: 'https://api.example.com/v1',
  apiFormat: 'openai',
} as any;

function input(over: Partial<HeadlessAgentRunnerInput> = {}): HeadlessAgentRunnerInput {
  return {
    sessionId: 'wf-1',
    initialMessages: [{ role: 'user', content: 'do it' }],
    systemPrompt: 'be an agent',
    workDir: '/work',
    agentConfig,
    permissionMode: 'bypass',
    ...over,
  };
}

const contract = (over = {}) => ({
  requireNonEmpty: true,
  requireDeliveryReport: true,
  acceptanceCommands: [{ command: 'pnpm test', timeoutMs: 5000 }],
  maxRepairTurns: 1,
  ...over,
});

describe('runHeadlessAgentTurnViaCore', () => {
  it('runs one core session per run and maps agent config to turn params', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      { type: 'reasoning_delta', content: 'hm' },
      { type: 'text_delta', content: 'hello ' },
      { type: 'text_delta', content: 'world' },
      { type: 'turn_complete', tokenUsage: { inputTokens: 10, outputTokens: 5, model: 'gpt-x' } },
    ]]);
    const chunks: string[] = [];
    const messages: string[] = [];
    const res = await runHeadlessAgentTurnViaCore(
      input({
        allowedTools: ['read_file', 'execute_command'],
        maxToolRounds: 4,
        onTextDelta: (c) => chunks.push(c),
        onAssistantMessage: (m) => { messages.push(m); },
      }),
      deps,
    );
    expect(res.finalText).toBe('hello world');
    expect(res.finalReasoning).toBe('hm');
    expect(res.tokenUsage).toEqual({ input_tokens: 10, output_tokens: 5, model: 'gpt-x' });
    expect(chunks).toEqual(['hello ', 'world']);
    expect(messages).toEqual(['hello world']);
    expect(res.completion).toBeUndefined();

    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: '/work', model: 'gpt-x' });
    const send = t.callsOf('turn.send')[0].params;
    expect(send).toMatchObject({
      sessionId: 'core-s1',
      text: 'do it',
      permissionMode: 'allow-all',
      executionMode: 'bypass',
      maxToolRounds: 4,
      allowedTools: ['read_file', 'execute_command'],
      model: 'gpt-x',
      provider: {
        id: 'openai-compatible', style: 'openai', baseUrl: 'https://api.example.com/v1',
        model: 'gpt-x', apiKey: 'sk-agent',
      },
    });
    expect(send.systemPrompt).toContain('be an agent');
    expect(send.systemPrompt).toContain('Tool Lane Constraints');
    expect(send.acceptanceCommands).toBeUndefined();
    // agent-specific provider travels per turn, global provider untouched
    expect(t.callsOf('config.set')).toHaveLength(0);
  });

  it('applies the global provider when the run has no agentConfig, and noTools sends []', async () => {
    const provider = { id: 'anthropic', style: 'anthropic', model: 'm', apiKey: 'k' };
    const { t, deps } = setup({ getGlobalProvider: () => provider });
    scriptTurns(t, [[{ type: 'turn_complete' }]]);
    await runHeadlessAgentTurnViaCore(input({ agentConfig: undefined, noTools: true }), deps);
    expect(t.callsOf('config.set')[0].params).toEqual({ key: 'provider', value: provider });
    const send = t.callsOf('turn.send')[0].params;
    expect(send.allowedTools).toEqual([]);
    expect(send.provider).toBeUndefined();
    expect(send.maxToolRounds).toBe(7); // settings default
  });

  it('surfaces tool events through callbacks with names and durations', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      { type: 'tool_call', tool: { id: 'c1', name: 'read_file', arguments: '{"path":"a"}' } },
      { type: 'tool_result', id: 'c1', content: 'file body', isError: false },
      { type: 'text_delta', content: 'done' },
      { type: 'turn_complete' },
    ]]);
    const calls: any[] = [];
    const results: any[] = [];
    const summaries: string[] = [];
    const res = await runHeadlessAgentTurnViaCore(
      input({
        onToolCall: (c) => { calls.push(c); },
        onToolResult: (r) => { results.push(r); },
        onToolSummary: (n, p) => summaries.push(`${n}:${p}`),
      }),
      deps,
    );
    expect(calls).toEqual([{ id: 'c1', name: 'read_file', arguments: '{"path":"a"}' }]);
    expect(results).toEqual([
      expect.objectContaining({ id: 'c1', name: 'read_file', result: 'file body', durationMs: expect.any(Number) }),
    ]);
    expect(summaries).toEqual(['read_file:file body']);
    expect(res.toolBudgetSummary.successfulCalls).toBe(1);
  });

  it('acceptance fail -> repair -> accept: hands the contract to the core and reports the repaired text', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      { type: 'text_delta', content: 'first attempt' },
      { type: 'completion_update', state: 'verifying' },
      { type: 'completion_update', state: 'running', detail: 'repair 1/1: acceptance_failed: 命令「pnpm test」退出码为 1。' },
      { type: 'text_delta', content: 'fixed answer' },
      { type: 'completion_update', state: 'verifying' },
      { type: 'completion_update', state: 'accepted' },
      { type: 'turn_complete', tokenUsage: { inputTokens: 30, outputTokens: 9 } },
    ]]);
    const statuses: string[] = [];
    let ledgerMd = '';
    const res = await runHeadlessAgentTurnViaCore(
      input({
        completion: contract(),
        onStatus: (m) => statuses.push(m),
        completionPersistLedger: (md) => { ledgerMd = md; },
      }),
      deps,
    );
    expect(t.callsOf('turn.send')[0].params).toMatchObject({
      requireDeliveryReport: true,
      acceptanceCommands: [{ command: 'pnpm test', timeoutMs: 5000 }],
      maxRepairTurns: 1,
    });
    expect(res.finalText).toBe('fixed answer');
    expect(res.completion).toMatchObject({ status: 'pass', repairs: 1 });
    expect(res.completion?.tokenUsage).toMatchObject({ input_tokens: 30, output_tokens: 9 });
    expect(statuses.some((s) => s.includes('repair 1/1'))).toBe(true);
    expect(ledgerMd).toContain('pnpm test');
  });

  it('throws CompletionRejectedError when the core rejects after its repair budget', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      { type: 'text_delta', content: 'nope' },
      { type: 'completion_update', state: 'stalled', detail: 'same tool 3x' },
      { type: 'completion_update', state: 'rejected', detail: 'acceptance_failed: 命令「x」退出码为 2。; no_progress' },
      { type: 'error', error: 'Completion rejected: ...' },
    ]]);
    let ledgerMd = '';
    const err = await runHeadlessAgentTurnViaCore(
      input({ completion: contract(), completionPersistLedger: (md) => { ledgerMd = md; } }),
      deps,
    ).catch((e) => e);
    expect(err).toBeInstanceOf(CompletionRejectedError);
    expect((err as CompletionRejectedError).reasons).toEqual([
      'acceptance_failed: 命令「x」退出码为 2。',
      'no_progress',
    ]);
    expect((err as CompletionRejectedError).stalled).toBe(true);
    expect(ledgerMd).toContain('failed');
  });

  it('retries acceptance failures on the next model of the trail via a second core turn', async () => {
    const { t, deps } = setup({
      getApiConfigs: () => [
        { id: 'cfg-b', provider: 'anthropic', apiKey: 'sk-b', model: 'big', baseUrl: 'https://b', apiFormat: 'anthropic' },
      ],
    });
    scriptTurns(t, [
      [
        { type: 'text_delta', content: 'weak' },
        { type: 'completion_update', state: 'rejected', detail: 'acceptance_failed: 命令「x」退出码为 1。' },
        { type: 'error', error: 'Completion rejected' },
      ],
      [
        { type: 'text_delta', content: 'strong' },
        { type: 'completion_update', state: 'accepted' },
        { type: 'turn_complete' },
      ],
    ]);
    const res = await runHeadlessAgentTurnViaCore(
      input({
        completion: contract(),
        completionModelTrail: ['cfg-a', 'cfg-b'],
        completionRetryOnModelTrail: true,
        onStatus: () => undefined,
      }),
      deps,
    );
    const sends = t.callsOf('turn.send');
    expect(sends).toHaveLength(2);
    expect(sends[0].params.sessionId).toBe(sends[1].params.sessionId); // same core session
    expect(sends[1].params.provider).toMatchObject({ id: 'anthropic', apiKey: 'sk-b', model: 'big' });
    expect(sends[1].params.maxRepairTurns).toBe(0);
    expect(sends[1].params.text).toContain('weak');
    expect(res.finalText).toBe('strong');
    expect(res.completion).toMatchObject({ status: 'pass', modelTrail: ['cfg-a', 'cfg-b'] });
  });

  it('cancel: aborting the signal cancels the core turn and throws AbortError', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      setTimeout(() => t.emit(ev(++seq, { type: 'text_delta', content: 'working' })), 0);
      return { turnId: 't1' };
    };
    t.handlers['turn.cancel'] = () => {
      setTimeout(() => {
        t.emit(ev(++seq, { type: 'status_update', message: 'turn cancelled' }));
        t.emit(ev(++seq, { type: 'turn_complete' }));
      }, 0);
      return { cancelled: true };
    };
    const ac = new AbortController();
    const p = runHeadlessAgentTurnViaCore(
      input({ signal: ac.signal, onTextDelta: () => ac.abort() }),
      deps,
    );
    const err = await p.catch((e) => e);
    expect(err).toBeInstanceOf(DOMException);
    expect(err.name).toBe('AbortError');
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
    expect(t.callsOf('turn.cancel')[0].params).toMatchObject({ sessionId: 'core-s1', turnId: 't1' });
  });

  it('an already-aborted signal never reaches the core turn', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[{ type: 'turn_complete' }]]);
    const ac = new AbortController();
    ac.abort();
    const err = await runHeadlessAgentTurnViaCore(input({ signal: ac.signal }), deps).catch((e) => e);
    expect(err.name).toBe('AbortError');
  });

  it('times out when the core stays silent past timeoutMs', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => ({ turnId: 't1' });
    const err = await runHeadlessAgentTurnViaCore(input({ timeoutMs: 20 }), deps).catch((e) => e);
    expect(String(err.message)).toMatch(/timed out after 20ms/);
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
  });

  describe('permissions', () => {
    it('maps legacy permission modes onto core modes', () => {
      expect(mapPermissionMode('bypass')).toBe('allow-all');
      expect(mapPermissionMode('plan-only')).toBe('allow-read-only');
      // Turbo: everything except an explicit plan-only is auto-approved (no ask prompts).
      expect(mapPermissionMode('standard')).toBe('allow-all');
      expect(mapPermissionMode('auto-edits')).toBe('allow-all');
      expect(mapPermissionMode(undefined)).toBe('allow-all');
    });

    it('plan-only runs are read-only in the core and refused calls reach onToolResult as errors', async () => {
      const { t, deps } = setup();
      scriptTurns(t, [[
        { type: 'tool_call', tool: { id: 'c1', name: 'write_file', arguments: '{}' } },
        { type: 'tool_result', id: 'c1', content: "Permission denied: the user or policy refused to run tool 'write_file'.", isError: true },
        { type: 'text_delta', content: 'cannot write' },
        { type: 'turn_complete' },
      ]]);
      const results: any[] = [];
      const res = await runHeadlessAgentTurnViaCore(
        input({ permissionMode: 'plan-only', onToolResult: (r) => { results.push(r); } }),
        deps,
      );
      expect(t.callsOf('turn.send')[0].params.permissionMode).toBe('allow-read-only');
      expect(results[0].result).toMatch(/Permission denied/);
      expect(res.finalText).toBe('cannot write');
    });

    it('a permission_request that still arrives is answered, and a denial maps to deny', async () => {
      const requestPermission = jest.fn(async () => 'deny' as const);
      const { t, deps } = setup({ requestPermission });
      t.handlers['turn.send'] = () => {
        setTimeout(() => t.emit(ev(++seq, {
          type: 'permission_request', requestId: 'p1',
          tool: { id: 'c1', name: 'execute_command', arguments: '{"command":"rm -rf x"}' },
          risk: 'high', suggestedScope: 'execute_command',
        })), 0);
        return { turnId: 't1' };
      };
      t.handlers['permission.respond'] = (p) => {
        expect(p).toEqual({ requestId: 'p1', decision: 'deny' });
        setTimeout(() => {
          t.emit(ev(++seq, { type: 'tool_result', id: 'c1', content: 'Permission denied: x', isError: true }));
          t.emit(ev(++seq, { type: 'turn_complete' }));
        }, 0);
        return {};
      };
      const results: any[] = [];
      await runHeadlessAgentTurnViaCore(
        input({
          permissionMode: 'standard',
          onToolResult: (r) => { results.push(r); },
        }),
        deps,
      );
      expect(t.callsOf('turn.send')[0].params.permissionMode).toBe('allow-all');
      expect(requestPermission).toHaveBeenCalledWith(
        expect.objectContaining({ requestId: 'p1', risk: 'high' }),
      );
      expect(t.callsOf('permission.respond')).toHaveLength(1);
      expect(results[0].result).toMatch(/Permission denied/);
    });

    it('a throwing permission prompt counts as deny', async () => {
      const { t, deps } = setup({ requestPermission: async () => { throw new Error('ui gone'); } });
      t.handlers['turn.send'] = () => {
        setTimeout(() => t.emit(ev(++seq, {
          type: 'permission_request', requestId: 'p9',
          tool: { id: 'c', name: 'bash', arguments: '{}' }, risk: 'high',
        })), 0);
        return { turnId: 't1' };
      };
      t.handlers['permission.respond'] = () => {
        setTimeout(() => t.emit(ev(++seq, { type: 'turn_complete' })), 0);
        return {};
      };
      await runHeadlessAgentTurnViaCore(input({ permissionMode: 'standard' }), deps);
      expect(t.callsOf('permission.respond')[0].params).toEqual({ requestId: 'p9', decision: 'deny' });
    });
  });

  describe('failures', () => {
    it('core crash mid-run (reconnect exhausted) rejects with the exit reason', async () => {
      const { t, deps } = setup();
      scriptTurns(t, [[{ type: 'text_delta', content: 'partial' }]]); // never terminates
      const onText = jest.fn(() => { t.failStarts = 5; t.exit({ code: 137, reason: 'killed' }); });
      const err = await runHeadlessAgentTurnViaCore(input({ onTextDelta: onText }), deps).catch((e) => e);
      expect(err).toBeInstanceOf(Error);
      expect(err.message).toMatch(/core exited \(code 137: killed\); reconnect failed/);
    });

    it('core restart that lost the turn rejects', async () => {
      const { t, deps } = setup();
      scriptTurns(t, [[{ type: 'text_delta', content: 'partial' }]]);
      t.handlers['events.replay'] = () => ({ events: [], truncated: false });
      t.handlers['session.resume'] = () => ({ lastSeq: 0 });
      const onText = jest.fn(() => t.exit({ code: 1 }));
      const err = await runHeadlessAgentTurnViaCore(input({ onTextDelta: onText }), deps).catch((e) => e);
      expect(err.message).toMatch(/running turn was lost/);
    });

    it('a core error event rejects with its message and the tool budget summary', async () => {
      const { t, deps } = setup();
      scriptTurns(t, [[{ type: 'error', error: 'model request failed: 401' }]]);
      const err = await runHeadlessAgentTurnViaCore(input(), deps).catch((e) => e);
      expect(err.message).toBe('model request failed: 401');
      expect(err.toolBudgetSummary).toBeDefined();
    });

    it('turn.send failure (session busy) is reported', async () => {
      const { t, deps } = setup();
      t.handlers['turn.send'] = () => {
        throw Object.assign(new Error('busy'), { name: 'CoreRpcError', code: -32001 });
      };
      const err = await runHeadlessAgentTurnViaCore(input(), deps).catch((e) => e);
      expect(err).toBeInstanceOf(Error);
    });
  });
});

describe('helpers', () => {
  it('coreIneligibleReason keeps legacy-only runs off the core', () => {
    expect(coreIneligibleReason(input())).toBeNull();
    expect(coreIneligibleReason(input({ toolExecutionSource: 'headless_agent' }))).toBeNull();
    expect(coreIneligibleReason(input({ toolExecutionSource: 'autoresearch_phase' }))).toMatch(/autoresearch/);
    expect(coreIneligibleReason(input({ rewriteToolArguments: (a) => a }))).toBe('rewriteToolArguments');
    expect(coreIneligibleReason(input({ allowToolExecution: () => ({ allowed: true }) }))).toBe('allowToolExecution');
    expect(coreIneligibleReason(input({ workDir: undefined, resolveWorkDir: async () => '/x' }))).toBe('resolveWorkDir');
    expect(coreIneligibleReason(input({ pipiOutputDir: '/o' }))).toBe('pipiOutputDir');
    expect(coreIneligibleReason(input({ completionWorkDir: '/other' }))).toMatch(/completionWorkDir/);
    expect(coreIneligibleReason(input({
      initialMessages: [{ role: 'user', content: 'x' }, { role: 'assistant', content: 'y', tool_calls: [{ id: 'a', name: 'n', arguments: '{}' }] }],
    }))).toBe('tool messages in history');
  });

  it('buildTurnText folds prior history into the user turn', () => {
    expect(buildTurnText([{ role: 'user', content: 'hi' }])).toBe('hi');
    const text = buildTurnText([
      { role: 'user', content: 'q1' },
      { role: 'assistant', content: 'a1' },
      { role: 'user', content: 'q2' },
    ]);
    expect(text).toContain('User: q1');
    expect(text).toContain('Assistant: a1');
    expect(text.endsWith('q2')).toBe(true);
  });

  it('agentConfigToProvider infers the style and fills the default base url', () => {
    expect(agentConfigToProvider({ ...agentConfig, apiFormat: '' as any, provider: 'anthropic', baseUrl: '' }))
      .toMatchObject({ id: 'anthropic', style: 'anthropic' });
    expect(agentConfigToProvider({ ...agentConfig, apiFormat: '' as any, provider: 'minimax' }).style).toBe('openai');
  });
});
