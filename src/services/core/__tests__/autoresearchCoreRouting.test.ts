import { CoreClient } from '../CoreClient';
import {
  coreIneligibleReason,
  runHeadlessAgentTurnViaCore,
  shouldRunHeadlessViaCore,
  type CoreAgentRunnerDeps,
} from '../coreAgentRunner';
import { CORE_EXPOSED_TOOLS, autoResearchCoreIneligibleReason } from '../autoresearchCoreEligibility';
import { resetCoreChatState } from '../coreChatRuntime';
import { shouldUseCliCore } from '../cliCoreSeam';
import { buildAutoResearchToolCatalog } from '@/services/autoresearch/toolCatalog';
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

function setup() {
  resetCoreChatState();
  seq = 0;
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

function scriptTurns(t: FakeTransport, turns: Body[][]) {
  let n = 0;
  t.handlers['turn.send'] = () => {
    const events = turns[n++] ?? [{ type: 'turn_complete' }];
    setTimeout(() => events.forEach((b) => t.emit(ev(++seq, b, 't1'))), 0);
    return { turnId: 't1' };
  };
}

const agentConfig = {
  configId: 'cfg-a', name: 'A', provider: 'openai-compatible', providerLabel: 'x', apiKey: 'sk',
  hasApiKey: true, hasBaseUrl: true, model: 'gpt-x', baseUrl: 'https://api.example.com/v1', apiFormat: 'openai',
} as any;

/** An iteration-style turn that needs nothing beyond exposed tools. */
function arInput(over: Partial<HeadlessAgentRunnerInput> = {}): HeadlessAgentRunnerInput {
  return {
    sessionId: 'autoresearch-1',
    initialMessages: [{ role: 'user', content: 'iterate' }],
    systemPrompt: 'research',
    workDir: '/iter',
    agentConfig,
    allowedTools: ['execute_command', 'read_file', 'write_file', 'create_directory'],
    toolExecutionSource: 'autoresearch_phase',
    permissionMode: 'bypass',
    executionMode: 'bypass',
    ...over,
  };
}

describe('autoresearch core eligibility', () => {
  it('CORE_EXPOSED_TOOLS covers the whole local autoresearch catalog (incl. get_current_workspace)', () => {
    const local = buildAutoResearchToolCatalog({ mode: 'local' } as any);
    expect(local.every((n) => CORE_EXPOSED_TOOLS.includes(n))).toBe(true);
    expect(CORE_EXPOSED_TOOLS).toHaveLength(10);
  });

  it('admits a hookless local turn over exposed tools', () => {
    expect(autoResearchCoreIneligibleReason(arInput())).toBeNull();
    expect(coreIneligibleReason(arInput())).toBeNull();
    expect(shouldRunHeadlessViaCore(arInput())).toBe(true);
  });

  it('admits the real chatAdapter shape (path rewrite + lane gate + get_current_workspace)', () => {
    const real = arInput({
      allowedTools: buildAutoResearchToolCatalog({ mode: 'local' } as any),
      rewriteToolArguments: (a) => a,
      pathRewrites: [{ from: '/exp', to: '/iter/code', except: ['/exp/runs', '/iter'] }],
      allowToolExecution: () => ({ allowed: true }),
    });
    expect(coreIneligibleReason(real)).toBeNull();
    expect(shouldRunHeadlessViaCore(real)).toBe(true);
  });

  it('keeps a rewrite function without its declarative pathRewrites on legacy', () => {
    const noDecl = arInput({
      allowedTools: buildAutoResearchToolCatalog({ mode: 'local' } as any),
      rewriteToolArguments: (a) => a,
      allowToolExecution: () => ({ allowed: true }),
    });
    expect(coreIneligibleReason(noDecl)).toMatch(/pathRewrites/);
    expect(shouldRunHeadlessViaCore(noDecl)).toBe(false);
  });

  it('non-autoresearch sources still reject rewrite/gate hooks', () => {
    const wf = (over: Partial<HeadlessAgentRunnerInput>) => arInput({ toolExecutionSource: 'workflow_agent', ...over });
    expect(coreIneligibleReason(wf({ rewriteToolArguments: (a) => a }))).toBe('rewriteToolArguments');
    expect(coreIneligibleReason(wf({ allowToolExecution: () => ({ allowed: true }) }))).toBe('allowToolExecution');
  });

  it.each([
    ['ssh tools', { allowedTools: buildAutoResearchToolCatalog({ mode: 'ssh' } as any) }, /ssh_exec/],
    ['no allowlist', { allowedTools: undefined }, /allowedTools/],
    ['empty allowlist', { allowedTools: [] }, /allowedTools/],
    ['non-bypass permission', { permissionMode: 'standard' as const }, /bypass/],
    ['no workDir', { workDir: undefined }, /workDir/],
  ])('rejects %s', (_n, over, re) => {
    expect(coreIneligibleReason(arInput(over as any))).toMatch(re);
  });

  it('falls back to legacy when the core is disabled (non-Tauri / useCliCore=0)', () => {
    (shouldUseCliCore as jest.Mock).mockReturnValueOnce(false);
    expect(shouldRunHeadlessViaCore(arInput())).toBe(false);
  });
});

describe('autoresearch turn via core', () => {
  it('success: streams text, reports tool calls/results to hooks, applies bypass + allowlist', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      { type: 'tool_call', tool: { id: 'c1', name: 'execute_command', arguments: '{"command":"python train.py"}' } },
      { type: 'tool_result', id: 'c1', content: '{"exit_code":0}', isError: false },
      { type: 'text_delta', content: 'done' },
      { type: 'turn_complete', tokenUsage: { inputTokens: 3, outputTokens: 2 } },
    ]]);
    const calls: string[] = [];
    const results: string[] = [];
    const res = await runHeadlessAgentTurnViaCore(arInput({
      onToolCall: (c) => { calls.push(c.name); },
      onToolResult: (r) => { results.push(r.result); },
    }), deps);
    expect(res.finalText).toBe('done');
    expect(calls).toEqual(['execute_command']);
    expect(results).toEqual(['{"exit_code":0}']);
    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: '/iter' });
    expect(t.callsOf('turn.send')[0].params).toMatchObject({
      permissionMode: 'allow-all',
      executionMode: 'bypass',
      allowedTools: ['execute_command', 'read_file', 'write_file', 'create_directory'],
    });
  });

  it('acceptance/metrics gate: accepted contract passes, rejected throws CompletionRejectedError', async () => {
    const contract = {
      requireNonEmpty: true,
      requireDeliveryReport: false,
      acceptanceCommands: [{ command: 'test -f metrics.json', timeoutMs: 5000 }],
      maxRepairTurns: 0,
    } as any;
    {
      const { t, deps } = setup();
      scriptTurns(t, [[
        { type: 'text_delta', content: 'ok' },
        { type: 'completion_update', state: 'accepted' },
        { type: 'turn_complete' },
      ]]);
      const res = await runHeadlessAgentTurnViaCore(arInput({ completion: contract }), deps);
      expect(res.completion?.status).toBe('pass');
      expect(t.callsOf('turn.send')[0].params.acceptanceCommands).toEqual([
        { command: 'test -f metrics.json', timeoutMs: 5000 },
      ]);
    }
    {
      const { t, deps } = setup();
      scriptTurns(t, [[
        { type: 'text_delta', content: 'no' },
        { type: 'completion_update', state: 'rejected', detail: 'acceptance_failed: metrics.json missing' },
        { type: 'error', error: 'Completion rejected' },
      ]]);
      const err = await runHeadlessAgentTurnViaCore(arInput({ completion: contract }), deps).catch((e) => e);
      expect(err).toBeInstanceOf(CompletionRejectedError);
    }
  });

  it('cancel: abort signal cancels the core turn and throws AbortError', async () => {
    const { t, deps } = setup();
    t.handlers['turn.send'] = () => {
      setTimeout(() => t.emit(ev(++seq, { type: 'text_delta', content: 'x' })), 0);
      return { turnId: 't1' };
    };
    const ac = new AbortController();
    const err = await runHeadlessAgentTurnViaCore(
      arInput({ signal: ac.signal, onTextDelta: () => ac.abort() }),
      deps,
    ).catch((e) => e);
    expect(err.name).toBe('AbortError');
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
  });

  it('crash mid-run: core exit with failed reconnect rejects', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[{ type: 'text_delta', content: 'partial' }]]);
    const err = await runHeadlessAgentTurnViaCore(
      arInput({ onTextDelta: () => { t.failStarts = 5; t.exit({ code: 137, reason: 'killed' }); } }),
      deps,
    ).catch((e) => e);
    expect(err.message).toMatch(/core exited \(code 137: killed\); reconnect failed/);
  });
});
