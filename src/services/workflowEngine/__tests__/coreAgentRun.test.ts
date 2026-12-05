import { beforeEach, describe, expect, it, jest } from '@jest/globals';
import type { WorkflowAgent } from '@/types/workflow';
import { CoreClient } from '@/services/core/CoreClient';
import { resetCoreChatState } from '@/services/core/coreChatRuntime';
import { ev, FakeTransport } from '@/services/core/__tests__/fakeTransport';

const mockInvoke = jest.fn<(...args: any[]) => Promise<any>>();
jest.mock('@tauri-apps/api/core', () => ({ invoke: (...a: any[]) => mockInvoke(...a) }));
jest.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: () => ({ listen: jest.fn(async () => () => undefined) }),
}));

const mockSettings = {
  apiConfigs: [
    { id: 'cfg-custom', provider: 'openai-compatible', apiKey: 'sk-test', model: 'gpt-x', baseUrl: 'https://api.example.com/v1', apiFormat: 'openai' },
  ],
  getActiveConfig: jest.fn(() => null),
  windowsShellProfile: 'auto',
  agentSettings: { maxToolRounds: 9 },
};
jest.mock('@/store/settingsStore', () => ({ useSettingsStore: { getState: () => mockSettings } }));
jest.mock('@/store', () => ({ useSettingsStore: { getState: () => mockSettings } }));

let coreOn = true;
let sharedClient: CoreClient;
jest.mock('@/services/core/cliCoreSeam', () => ({
  shouldUseCliCore: () => coreOn,
  getSharedCoreClient: async () => sharedClient,
  readActiveProviderConfig: () => null,
  requestPermissionViaModal: async () => 'deny',
}));

const mockLegacyHeadless = jest.fn<(...args: any[]) => Promise<any>>();
jest.mock('@/services/headless/agentRunner', () => {
  const actual = jest.requireActual('@/services/headless/agentRunner') as any;
  return {
    ...actual,
    runHeadlessAgentTurnLegacy: (...a: any[]) => mockLegacyHeadless(...a),
    // keep the real dispatcher but make it call the mocked legacy runner
    runHeadlessAgentTurn: (input: any) => {
      const core = jest.requireActual('@/services/core/coreAgentRunner') as any;
      return core.shouldRunHeadlessViaCore(input)
        ? core.runHeadlessAgentTurnViaCore(input)
        : mockLegacyHeadless(input);
    },
  };
});

import { runAgentWithRetry } from '../agentRunner';
import { WorkflowTranscriptManager } from '../transcript';

const agent: WorkflowAgent = {
  id: 'agent-1',
  name: 'Coder',
  position: { x: 0, y: 0 },
  status: 'idle',
  outputRoutes: [],
  execution: { mode: 'single' },
  retryPolicy: { maxAttempts: 1, backoffMs: 0, fallbackConfigIds: [] },
  model: { configId: 'cfg-custom' },
  acceptanceCommands: [{ command: 'pnpm test' }],
} as any;

let seq = 0;
function script(t: FakeTransport, events: Array<Record<string, unknown>>) {
  t.handlers['turn.send'] = () => {
    setTimeout(() => events.forEach((b) => t.emit(ev(++seq, b, 't1'))), 0);
    return { turnId: 't1' };
  };
}

describe('workflow agent execution through the CLI core', () => {
  let t: FakeTransport;
  beforeEach(() => {
    jest.clearAllMocks();
    coreOn = true;
    seq = 0;
    resetCoreChatState();
    t = new FakeTransport();
    sharedClient = new CoreClient(t, { reconnectDelayMs: 0, maxReconnectAttempts: 1 });
    mockInvoke.mockResolvedValue({ content: 'legacy-direct-invoke' });
  });

  it('runs the agent on a core session; tool events land in the transcript; acceptance is the core\'s', async () => {
    script(t, [
      { type: 'tool_call', tool: { id: 'c1', name: 'write_file', arguments: '{"path":"a.ts"}' } },
      { type: 'tool_result', id: 'c1', content: 'wrote a.ts', isError: false },
      { type: 'completion_update', state: 'verifying' },
      { type: 'text_delta', content: 'all done' },
      { type: 'completion_update', state: 'accepted' },
      { type: 'turn_complete', tokenUsage: { inputTokens: 3, outputTokens: 2 } },
    ]);
    const transcript = new WorkflowTranscriptManager();
    const chunks: string[] = [];
    const out = await runAgentWithRetry(
      agent,
      'build it',
      {
        runId: 'r1',
        workDir: '/proj',
        transcript,
        acceptanceCommands: [{ command: 'pnpm test' }],
        onStreamChunk: (_id, chunk) => chunks.push(chunk),
      },
    );
    expect(out).toBe('all done');
    expect(chunks).toEqual(['all done']);
    expect(mockLegacyHeadless).not.toHaveBeenCalled();
    expect(mockInvoke).not.toHaveBeenCalled();

    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: '/proj' });
    expect(t.callsOf('turn.send')[0].params).toMatchObject({
      permissionMode: 'allow-all',
      maxToolRounds: 3, // agent.execution.maxRounds default
      requireDeliveryReport: true,
      acceptanceCommands: [{ command: 'pnpm test' }],
      provider: { id: 'openai-compatible', apiKey: 'sk-test', model: 'gpt-x' },
    });
    const types = transcript.get('agent-1').map((e) => `${e.type}:${e.toolName ?? ''}`);
    expect(types).toContain('user_prompt_injected:');
    expect(types).toContain('tool_called:write_file');
    expect(types).toContain('tool_result:write_file');
    expect(types).toContain('tool_result:completion_ledger');
  });

  it('a core failure surfaces instead of silently re-running through the legacy direct invoke', async () => {
    script(t, [{ type: 'error', error: 'model request failed: boom' }]);
    const transcript = new WorkflowTranscriptManager();
    await expect(
      runAgentWithRetry(agent, 'x', { runId: 'r2', transcript }),
    ).rejects.toThrow('model request failed: boom');
    expect(mockInvoke).not.toHaveBeenCalled();
  });

  it('keeps the legacy runner when the core is off', async () => {
    coreOn = false;
    mockLegacyHeadless.mockResolvedValue({ finalText: 'legacy ok', finalReasoning: '', toolBudgetSummary: {} });
    const out = await runAgentWithRetry(agent, 'x', { runId: 'r3', transcript: new WorkflowTranscriptManager() });
    expect(out).toBe('legacy ok');
    expect(t.callsOf('turn.send')).toHaveLength(0);
  });
});
