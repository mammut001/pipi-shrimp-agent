/** @jest-environment jsdom */
import { act, fireEvent, render, screen } from '@testing-library/react';

import { useOrchestratorStore, type OrchWorker } from '@/store/orchestratorStore';
import { OrchestratorPanel, OrchestratorSection } from '../OrchestratorPanel';
import { OrchestratorChip } from '../OrchestratorChip';
import { WorkerDrawer } from '../WorkerDrawer';
import { formatUsd, roleTheme, statusTheme, truncate } from '../orchestratorTheme';

jest.mock('@/i18n', () => ({
  t: (key: string, o?: Record<string, string | number>) => {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    let s: string = (require('@/i18n/locales/en-US').default as Record<string, string>)[key] ?? key;
    for (const [k, v] of Object.entries(o ?? {})) s = s.replace(`{${k}}`, String(v));
    return s;
  },
}));

const cancel = jest.fn(async () => undefined);
jest.mock('@/services/core/orchestratorFeed', () => ({
  cancelOrchestratorWorker: (id: string) => cancel(id),
}));

const worker = (over: Partial<OrchWorker>): OrchWorker => ({
  agentId: 'a1',
  agentSessionId: 'ws1',
  role: 'code',
  profile: null,
  model: 'm',
  task: 'Implement the thing',
  status: 'running',
  startedAtMs: Date.now(),
  elapsedMs: null,
  lastActivity: 'reading file',
  activity: [{ kind: 'tool', summary: 'read x' }],
  transcript: [
    { kind: 'text', text: 'hello transcript' },
    { kind: 'tool', id: 't1', name: 'read_file', args: '{"p":1}', result: 'res', isError: false },
  ],
  summary: null,
  usage: { inputTokens: 100, outputTokens: 20, cacheReadTokens: 50 },
  costUsd: 0.01,
  ...over,
});

function seed(workers: OrchWorker[], cost = null as null | { orchestratorUsd: number; workersUsd: number; savedEstimateUsd: number | null }) {
  useOrchestratorStore.setState({
    chatToCore: { chat: 'core' },
    sessions: {
      core: {
        coreSessionId: 'core',
        order: workers.map((w) => w.agentId),
        workers: Object.fromEntries(workers.map((w) => [w.agentId, w])),
        cost,
      },
    },
  });
}

beforeEach(() => {
  cancel.mockClear();
  useOrchestratorStore.getState().reset();
  useOrchestratorStore.getState().setMode('auto');
  useOrchestratorStore.getState().setOrchestratorConfig(null);
});

describe('theme', () => {
  it('maps status, role and formats', () => {
    expect(statusTheme('done').glyph).toBe('✓');
    expect(statusTheme('failed').glyph).toBe('✕');
    expect(statusTheme('timed_out').glyph).not.toBe(statusTheme('failed').glyph);
    expect(roleTheme('explore').chip).toContain('sky');
    expect(roleTheme('code').chip).toContain('violet');
    expect(truncate('x'.repeat(40), 28)).toHaveLength(28);
    // columns, not characters: Chinese characters take two
    const zh = truncate('在当前目录创建一个脚本并运行它然后把结果写进说明文件里面', 28);
    expect(zh.endsWith('…')).toBe(true);
    expect(Array.from(zh).length - 1).toBeLessThanOrEqual(13); // 13 hanzi = 26 columns + the ellipsis
    expect(truncate('在当前目录', 28)).toBe('在当前目录');
    // never splits an emoji
    expect(truncate('\u{1F600}'.repeat(20), 9)).toMatch(/^(\u{1F600}){4}…$/u);
    expect(formatUsd(0.12345)).toBe('$0.1235');
    expect(formatUsd(2.345)).toBe('$2.35');
  });
});

describe('OrchestratorPanel', () => {
  it('renders one node per worker with aria labels and glyphs, and selects on click/keyboard', () => {
    seed([worker({}), worker({ agentId: 'a2', status: 'failed', role: 'review' })]);
    render(<OrchestratorPanel chatSessionId="chat" />);
    const n1 = screen.getByTestId('orch-node-a1');
    const n2 = screen.getByTestId('orch-node-a2');
    expect(n1.getAttribute('aria-label')).toContain('Implement the thing');
    expect(n2.getAttribute('data-status')).toBe('failed');
    expect(screen.getByTestId('orch-glyph-a2').textContent).toBe('✕');
    fireEvent.click(n1);
    expect(useOrchestratorStore.getState().selected).toEqual({ coreSessionId: 'core', agentId: 'a1' });
    // the card now shows a1's details inline; go back to the graph to pick the other node
    fireEvent.click(screen.getByText(/Back to graph/));
    fireEvent.keyDown(screen.getByTestId('orch-node-a2'), { key: 'Enter' });
    expect(useOrchestratorStore.getState().selected?.agentId).toBe('a2');
  });

  it('shows the profile name with the role as a dim chip, keeping the role colour', () => {
    seed([worker({ profile: 'tester' }), worker({ agentId: 'a2' })]);
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByTestId('orch-node-a1').getAttribute('aria-label')).toContain('tester worker');
    expect(screen.getByTestId('orch-node-a2').getAttribute('aria-label')).not.toContain('tester');
  });

  it('shows cost pills and counter; saved only when positive', () => {
    seed([worker({})], { orchestratorUsd: 0.5, workersUsd: 0.25, savedEstimateUsd: 0 });
    const { rerender } = render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByText(/0\.5000/)).toBeTruthy();
    expect(screen.getByText('1 running / 1 total')).toBeTruthy();
    expect(screen.queryByText(/saved/)).toBeNull();
    seed([worker({})], { orchestratorUsd: 0.5, workersUsd: 0.25, savedEstimateUsd: 0.1 });
    rerender(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByText(/saved \$0\.1000/)).toBeTruthy();
  });

  it('mode control calls setMode; sub-agent model button only when on; empty state', () => {
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.queryByTestId('orch-subs-model')).toBeNull();
    fireEvent.click(screen.getByText('on'));
    expect(useOrchestratorStore.getState().mode).toBe('on');
    expect(screen.getByTestId('orch-ghost-explore')).toBeTruthy();
    expect(screen.queryByTestId('orch-empty')).toBeNull();
    expect(screen.getByTestId('orch-subs-model').textContent).toContain('inherit');
  });

  it('collapse hides the graph but keeps the bar', () => {
    seed([worker({})]);
    render(<OrchestratorPanel chatSessionId="chat" />);
    fireEvent.click(screen.getByLabelText('Collapse orchestrator graph'));
    expect(screen.queryByTestId('orch-graph')).toBeNull();
    expect(screen.getByTestId('orch-bar')).toBeTruthy();
  });
});

describe('inline detail view', () => {
  it('a node click swaps the graph for the details; Back and Esc return to the graph', () => {
    seed([worker({})]);
    render(<OrchestratorPanel chatSessionId="chat" />);
    fireEvent.click(screen.getByTestId('orch-node-a1'));
    expect(screen.getByTestId('worker-drawer')).toBeTruthy();
    expect(screen.queryByTestId('orch-graph')).toBeNull();
    fireEvent.click(screen.getByText(/Back to graph/));
    expect(screen.getByTestId('orch-graph')).toBeTruthy();
    expect(screen.queryByTestId('worker-drawer')).toBeNull();
    fireEvent.click(screen.getByTestId('orch-node-a1'));
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.getByTestId('orch-graph')).toBeTruthy();
  });
});

describe('OrchestratorSection and chip', () => {
  it('render nothing with mode auto, no workers and no enabled config', () => {
    const { container } = render(<><OrchestratorSection chatSessionId="chat" /><OrchestratorChip chatSessionId="chat" /></>);
    expect(container.firstChild).toBeNull();
  });
  it('show with workers: chip counts running and opens the panel via onOpen', () => {
    (window as any).innerWidth = 1400;
    seed([worker({}), worker({ agentId: 'a2', status: 'done' })]);
    const onOpen = jest.fn();
    render(<><OrchestratorSection chatSessionId="chat" /><OrchestratorChip chatSessionId="chat" onOpen={onOpen} /></>);
    expect(screen.getByTestId('orchestrator-panel')).toBeTruthy();
    fireEvent.click(screen.getByTestId('orch-chip'));
    expect(onOpen).toHaveBeenCalled();
    expect(screen.getByTestId('orch-chip').textContent).toBe('Orchestrator · 1 running');
  });
  it('narrow window: the right panel cannot show, so the chip expands the section inline', () => {
    (window as any).innerWidth = 1000;
    seed([worker({})]);
    const onOpen = jest.fn();
    render(<OrchestratorChip chatSessionId="chat" onOpen={onOpen} />);
    fireEvent.click(screen.getByTestId('orch-chip'));
    expect(onOpen).not.toHaveBeenCalled();
    expect(screen.getByTestId('orch-chip-inline')).toBeTruthy();
    expect(screen.getByTestId('orchestrator-panel')).toBeTruthy();
    fireEvent.click(screen.getByTestId('orch-chip'));
    expect(screen.queryByTestId('orch-chip-inline')).toBeNull();
  });
  it('mode on without workers: idle chip', () => {
    useOrchestratorStore.getState().setMode('on');
    render(<OrchestratorChip chatSessionId="chat" />);
    expect(screen.getByTestId('orch-chip').textContent).toBe('Orchestrator on · idle');
  });
});

describe('WorkerDrawer', () => {
  const open = () => act(() => useOrchestratorStore.getState().select({ coreSessionId: 'core', agentId: 'a1' }));

  it('shows the profile as the title with the role as a dim chip', () => {
    seed([worker({ profile: 'tester' })]);
    render(<WorkerDrawer chatSessionId="chat" />);
    open();
    expect(screen.getByTestId('worker-drawer').getAttribute('aria-label')).toBe('tester');
    expect(screen.getByTestId('drawer-role')).toBeTruthy();
  });

  it('renders null with no selection', () => {
    seed([worker({})]);
    const { container } = render(<WorkerDrawer chatSessionId="chat" />);
    expect(container.firstChild).toBeNull();
  });

  it('running: shows task/transcript, cancels, closes on Escape', () => {
    seed([worker({})]);
    render(<WorkerDrawer chatSessionId="chat" />);
    open();
    expect(screen.getByText('Implement the thing')).toBeTruthy();
    expect(screen.getByText('hello transcript')).toBeTruthy();
    expect(screen.getByText('read_file', { exact: false })).toBeTruthy();
    expect(screen.getByText(/cached 50 \(50%\)/)).toBeTruthy();
    fireEvent.click(screen.getByText('Cancel worker'));
    expect(cancel).toHaveBeenCalledWith('a1');
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(useOrchestratorStore.getState().selected).toBeNull();
    expect(screen.queryByTestId('worker-drawer')).toBeNull();
  });

  it('finished: shows summary and no cancel button', () => {
    seed([worker({ status: 'done', elapsedMs: 65000, summary: 'All finished' })]);
    render(<WorkerDrawer chatSessionId="chat" />);
    open();
    expect(screen.getByTestId('drawer-summary').textContent).toBe('All finished');
    expect(screen.queryByText('Cancel worker')).toBeNull();
    expect(screen.getByText('1m 05s')).toBeTruthy();
  });
});
