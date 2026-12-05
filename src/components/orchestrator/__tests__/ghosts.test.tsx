/** @jest-environment jsdom */
import { act, fireEvent, render, screen } from '@testing-library/react';

import type { OrchestratorConfig } from '@/services/core/protocol';
import {
  buildSlots,
  loadOrchestratorConfig,
  mergeSlots,
  useOrchestratorStore,
  type OrchWorker,
} from '@/store/orchestratorStore';
import { OrchestratorPanel } from '../OrchestratorPanel';
import { setOrchestratorConfigApi } from '../orchestratorConfigApi';

jest.mock('@/i18n', () => ({
  t: (key: string, o?: Record<string, string | number>) => {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    let s: string = (require('@/i18n/locales/en-US').default as Record<string, string>)[key] ?? key;
    for (const [k, v] of Object.entries(o ?? {})) s = s.replace(`{${k}}`, String(v));
    return s;
  },
}));
jest.mock('@/services/core/orchestratorFeed', () => ({ cancelOrchestratorWorker: jest.fn() }));
jest.mock('@/services/core/cliCoreSeam', () => ({
  shouldUseCliCore: () => false,
  getSharedCoreClient: jest.fn(),
}));

const cfg: OrchestratorConfig = {
  enabled: false,
  defaultWorkerModel: 'sub-m',
  workerModels: { explore: 'haiku-e' },
  workerProfiles: {
    zed: { role: 'code' },
    tester: { role: 'review', model: 'claude-haiku-x' },
  },
};

const worker = (over: Partial<OrchWorker>): OrchWorker => ({
  agentId: 'a1', agentSessionId: 'ws1', role: 'code', profile: null, model: 'm', task: 'Do it',
  status: 'running', startedAtMs: Date.now(), elapsedMs: null, lastActivity: null, activity: [],
  transcript: [], summary: null, usage: null, costUsd: null, ...over,
});

function seed(workers: OrchWorker[]) {
  useOrchestratorStore.setState({
    chatToCore: { chat: 'core' },
    sessions: {
      core: { coreSessionId: 'core', order: workers.map((w) => w.agentId), workers: Object.fromEntries(workers.map((w) => [w.agentId, w])), cost: null },
    },
  });
}

beforeEach(() => {
  useOrchestratorStore.getState().reset();
  useOrchestratorStore.getState().setMode('auto');
  useOrchestratorStore.getState().setOrchestratorConfig(null);
});

describe('buildSlots', () => {
  it('four roles first, then profiles alphabetically, with model resolution and inherit', () => {
    const slots = buildSlots(cfg);
    expect(slots.map((s) => s.key)).toEqual(['explore', 'code', 'review', 'general', 'tester', 'zed']);
    expect(slots.map((s) => s.model)).toEqual(['haiku-e', 'sub-m', 'sub-m', 'sub-m', 'claude-haiku-x', 'sub-m']);
    expect(slots[5]).toMatchObject({ profile: 'zed', role: 'code' });
    expect(buildSlots(null).every((s) => s.model === null)).toBe(true);
  });
});

describe('mergeSlots', () => {
  it('a worker takes its slot (profile first), extras are appended, empty slots stay ghosts', () => {
    const slots = buildSlots(cfg);
    const nodes = mergeSlots(slots, [
      worker({ agentId: 'p', role: 'review', profile: 'tester' }),
      worker({ agentId: 'c1' }),
      worker({ agentId: 'c2' }),
      worker({ agentId: 'u', role: 'explore', profile: 'gone' }),
    ]);
    const tag = (n: (typeof nodes)[number]) => (n.kind === 'ghost' ? `g:${n.slot.key}` : `w:${n.worker.agentId}`);
    expect(nodes.map(tag)).toEqual(['g:explore', 'w:c1', 'g:review', 'g:general', 'w:p', 'g:zed', 'w:c2', 'w:u']);
  });
});

describe('ghost graph', () => {
  it('mode on, no workers: all ghosts, glyph, aria label, dashed static branches, no empty text', () => {
    useOrchestratorStore.getState().setMode('on');
    useOrchestratorStore.getState().setOrchestratorConfig(cfg);
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByTestId('orch-main')).toBeTruthy();
    const g = screen.getByTestId('orch-ghost-tester');
    expect(g.getAttribute('role')).toBe('button');
    expect(g.getAttribute('aria-label')).toBe('tester standby, model claude-haiku-x');
    expect(g.textContent).toContain('○');
    expect(screen.getByTestId('orch-graph').getAttribute('data-idle')).toBe('true');
    const edge = screen.getByTestId('orch-edge-ghost-tester');
    expect(edge.getAttribute('stroke-dasharray')).toBe('4 4');
    expect(edge.getAttribute('class')).toBeNull();
    expect(screen.queryByTestId('orch-empty')).toBeNull();
  });

  it('inherit label when no model is assigned', () => {
    useOrchestratorStore.getState().setMode('on');
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByTestId('orch-ghost-general').getAttribute('aria-label')).toBe('general standby, model inherit');
  });

  it('auto mode shows nothing unless the persisted config is enabled', () => {
    const { rerender } = render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.queryByTestId('orch-graph')).toBeNull();
    useOrchestratorStore.getState().setOrchestratorConfig(cfg);
    rerender(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.queryByTestId('orch-graph')).toBeNull();
    useOrchestratorStore.getState().setOrchestratorConfig({ ...cfg, enabled: true });
    rerender(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByTestId('orch-ghost-explore')).toBeTruthy();
  });

  it('a spawned worker replaces its ghost; other slots stay ghosts; extras are appended', () => {
    useOrchestratorStore.getState().setMode('on');
    useOrchestratorStore.getState().setOrchestratorConfig(cfg);
    seed([worker({ agentId: 'p', role: 'review', profile: 'tester' }), worker({ agentId: 'c1' }), worker({ agentId: 'c2' })]);
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.queryByTestId('orch-ghost-tester')).toBeNull();
    expect(screen.queryByTestId('orch-ghost-code')).toBeNull();
    expect(screen.getByTestId('orch-node-p').getAttribute('data-status')).toBe('running');
    expect(screen.getByTestId('orch-node-c2')).toBeTruthy();
    expect(screen.getByTestId('orch-ghost-explore')).toBeTruthy();
    expect(screen.getByTestId('orch-graph').getAttribute('data-idle')).toBe('false');
  });

  it('click and Enter on a ghost open the model picker (toggle), no read-only popover', () => {
    setOrchestratorConfigApi({ loadModels: () => new Promise(() => undefined), saveSlotModel: jest.fn() });
    useOrchestratorStore.getState().setMode('on');
    useOrchestratorStore.getState().setOrchestratorConfig(cfg);
    render(<OrchestratorPanel chatSessionId="chat" />);
    fireEvent.click(screen.getByTestId('orch-ghost-tester'));
    expect(screen.getByTestId('orch-model-picker').textContent).toContain('Model for tester');
    expect(screen.queryByTestId('orch-slot-popover')).toBeNull();
    fireEvent.keyDown(screen.getByTestId('orch-ghost-explore'), { key: 'Enter' });
    expect(screen.getByTestId('orch-model-picker').textContent).toContain('Model for explore');
    fireEvent.keyDown(screen.getByTestId('orch-ghost-explore'), { key: 'Enter' });
    expect(screen.queryByTestId('orch-model-picker')).toBeNull();
    setOrchestratorConfigApi();
  });
});

describe('loadOrchestratorConfig', () => {
  it('stores an object value; failures and non-objects are silent', async () => {
    await loadOrchestratorConfig({ getConfig: async () => ({ value: cfg }) });
    expect(useOrchestratorStore.getState().orchestratorConfig).toEqual(cfg);
    useOrchestratorStore.getState().setOrchestratorConfig(null);
    await expect(loadOrchestratorConfig({ getConfig: async () => { throw new Error('down'); } })).resolves.toBeUndefined();
    await loadOrchestratorConfig({ getConfig: async () => ({ value: null }) });
    expect(useOrchestratorStore.getState().orchestratorConfig).toBeNull();
  });
});

describe('ghosts only while orchestrator mode is on', () => {
  it('a lone worker draws no standby nodes with mode auto and no config, or a disabled config', () => {
    seed([worker({})]);
    const { container, rerender } = render(<OrchestratorPanel chatSessionId="chat" />);
    expect(container.querySelectorAll('[data-testid^="orch-edge-ghost-"]')).toHaveLength(0);
    act(() => useOrchestratorStore.getState().setOrchestratorConfig(cfg));
    rerender(<OrchestratorPanel chatSessionId="chat" />);
    expect(container.querySelectorAll('[data-testid^="orch-edge-ghost-"]')).toHaveLength(0);
  });
});
