/** @jest-environment jsdom */
import { act } from 'react';
import { createRoot } from 'react-dom/client';

import { useOrchestratorStore, type OrchWorker } from '@/store/orchestrator';
import { WorkerDrawer } from '@/ui/orchestrator/WorkerDrawer';
import { t } from '@/ui/orchestrator/strings';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const worker: OrchWorker = {
  agentId: 'a1', agentSessionId: 'ws1', role: 'code', profile: null, model: 'claude-opus-5-5', task: 'Do it',
  status: 'done', startedAtMs: 0, elapsedMs: 12_000, lastActivity: 'Done: The roman numerals work.',
  activity: Array.from({ length: 12 }, (_, i) => ({ kind: 'tool', summary: `read_file f${i}.py` })),
  transcript: [{ kind: 'text', text: 'line\n'.repeat(80) }], summary: 'Files touched: textkit/roman.py', usage: null, costUsd: 0.05,
} as OrchWorker;

const roots: ReturnType<typeof createRoot>[] = [];
afterEach(() => {
  act(() => roots.splice(0).forEach((r) => r.unmount()));
  document.body.innerHTML = '';
});

function render() {
  useOrchestratorStore.setState({
    sessions: { s1: { workers: { a1: worker } } } as never,
    selected: { coreSessionId: 's1', agentId: 'a1' },
  } as never);
  const el = document.createElement('div');
  document.body.appendChild(el);
  const root = createRoot(el);
  roots.push(root);
  act(() => root.render(<WorkerDrawer sessionId="s1" />));
  return el;
}

describe('WorkerDrawer layout', () => {
  it('fills the panel and gives the transcript the remaining height', () => {
    const el = render();
    const drawer = el.querySelector('[data-testid="worker-drawer"]') as HTMLElement;
    // No fixed 480 px box: the drawer is as tall as the panel.
    expect(drawer.className).toContain('h-full');
    expect(drawer.className).not.toContain('max-h-[480px]');
    // The transcript grows into the free space (a 12-line box left most of the panel empty).
    const transcript = el.querySelector('[data-testid="orch-transcript"]') as HTMLElement;
    expect(transcript.className).toContain('flex-1');
    expect(transcript.className).not.toMatch(/max-h-/);
    expect(transcript.parentElement?.className).toContain('flex-1');
    // Every section is there, summary included (it used to be below the fold of the small box).
    expect(el.querySelector('[data-testid="drawer-summary"]')?.textContent).toContain('textkit/roman.py');
    expect(el.textContent).toContain('Done: The roman numerals work.');
  });

  it('labels the sub-agent model as the default for workers', () => {
    expect(t('orch.subsModel', { model: 'claude-haiku-5-5' })).toBe('default worker: claude-haiku-5-5');
  });
});
