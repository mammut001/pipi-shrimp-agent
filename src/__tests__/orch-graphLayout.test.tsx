/** @jest-environment jsdom */
import { buildSlots, mergeSlots, type OrchWorker } from '@/store/orchestrator';
import { centerScrollTop, computeLayout, GHOST_ROW, GRAPH_CAP, LIVE_ROW, MIN_HEIGHT, PAD_BOTTOM, PAD_TOP } from '@/ui/orchestrator/graphLayout';

const worker = (over: Partial<OrchWorker>): OrchWorker => ({
  agentId: 'a1', agentSessionId: 'ws1', role: 'code', profile: null, model: 'm', task: 'Do it',
  status: 'running', startedAtMs: 0, elapsedMs: null, lastActivity: null, activity: [],
  transcript: [], summary: null, usage: null, costUsd: null, ...over,
});

describe('computeLayout', () => {
  it('uses cumulative heights and centres main', () => {
    const l = computeLayout(['ghost', 'live', 'ghost']);
    expect(l.height).toBe(PAD_TOP + GHOST_ROW + LIVE_ROW + GHOST_ROW + PAD_BOTTOM);
    expect(l.ys[1] - l.ys[0]).toBeGreaterThan(GHOST_ROW);
    expect(l.mainY).toBe(l.height / 2);
  });
  it('ghost rows are shorter than live rows', () => {
    expect(GHOST_ROW).toBeLessThan(LIVE_ROW);
    expect(computeLayout(['ghost', 'ghost', 'ghost']).height).toBeLessThan(computeLayout(['live', 'live', 'live']).height);
  });
  it('a lone row is padded to the minimum height and stays centred', () => {
    const l = computeLayout(['live']);
    expect(l.height).toBe(MIN_HEIGHT);
    expect(l.ys[0]).toBe(l.mainY);
  });
  it('idle graph with 6 slots fits the cap at 1:1 (never scaled up)', () => {
    const nodes = mergeSlots(
      buildSlots({ enabled: true, workerProfiles: { a: { role: 'code' }, b: { role: 'review' } } } as never),
      [],
    );
    expect(nodes).toHaveLength(6);
    const l = computeLayout(nodes.map((n) => n.kind));
    expect(l.height).toBeLessThanOrEqual(GRAPH_CAP);
  });
  it('a live node replaces its ghost row in place and keeps order', () => {
    const slots = buildSlots({ enabled: true, workerProfiles: { tester: { role: 'review' } } } as never);
    const nodes = mergeSlots(slots, [worker({ agentId: 'x', role: 'review', profile: 'tester' })]);
    expect(nodes.map((n) => n.kind)).toEqual(['ghost', 'ghost', 'ghost', 'ghost', 'live']);
    expect(nodes.map((n) => (n.kind === 'ghost' ? n.slot.key : n.worker.agentId)).slice(0, 4)).toEqual(slots.slice(0, 4).map((s) => s.key));
    const l = computeLayout(nodes.map((n) => n.kind));
    expect(l.ys).toEqual([...l.ys].sort((a, b) => a - b));
  });
});

describe('centerScrollTop', () => {
  it('centres main in the visible area', () => {
    expect(centerScrollTop(400, 1, 320, 800)).toBe(240);
    expect(centerScrollTop(200, 2, 320, 1000)).toBe(240);
  });
  it('clamps and handles no overflow', () => {
    expect(centerScrollTop(100, 1, 320, 800)).toBe(0);
    expect(centerScrollTop(780, 1, 320, 800)).toBe(480);
    expect(centerScrollTop(100, 1, 320, 300)).toBe(0);
  });
});
