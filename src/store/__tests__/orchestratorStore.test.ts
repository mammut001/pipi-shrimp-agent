import type { AgentSummary, CoreEvent } from '@/services/core/protocol';
import {
  buildOrchestratorOverride,
  hydrateSession,
  orderedWorkers,
  reduceEvent,
  type OrchestratorData,
} from '../orchestratorStore';

const P = 'parent';
const empty: OrchestratorData = { sessions: {}, workerIndex: {} };
const e = (sessionId: string, body: Record<string, unknown>) =>
  ({ sessionId, turnId: null, seq: 1, ...body }) as CoreEvent;
const started = (n: number) =>
  e(P, {
    type: 'agent_started',
    agentId: `a${n}`,
    parentSessionId: P,
    agentSessionId: `w${n}`,
    role: 'explore',
    model: 'm',
    task: `task ${n}`,
  });
const run = (events: CoreEvent[], from = empty) => events.reduce((d, ev) => reduceEvent(d, ev, 1000), from);
const worker = (d: OrchestratorData, id: string) => d.sessions[P].workers[id];

describe('reduceEvent', () => {
  it('spawns workers in order and indexes their sessions', () => {
    const d = run([started(1), started(2), started(3)]);
    expect(orderedWorkers(d.sessions[P]).map((w) => w.agentId)).toEqual(['a1', 'a2', 'a3']);
    expect(d.workerIndex.w2).toEqual({ parent: P, agentId: 'a2' });
    expect(worker(d, 'a1')).toMatchObject({ status: 'running', startedAtMs: 1000, elapsedMs: null });
  });

  it('caps activity at 60 lines and tracks the last one', () => {
    const acts = Array.from({ length: 70 }, (_, i) =>
      e(P, { type: 'agent_activity', agentId: 'a1', kind: 'tool', summary: `s${i}` }),
    );
    const w = worker(run([started(1), ...acts]), 'a1');
    expect(w.activity).toHaveLength(60);
    expect(w.activity[0].summary).toBe('s10');
    expect(w.lastActivity).toBe('s69');
  });

  it('merges text deltas and pairs tool results with calls', () => {
    const w = worker(
      run([
        started(1),
        e('w1', { type: 'text_delta', content: 'he' }),
        e('w1', { type: 'text_delta', content: 'llo' }),
        e('w1', { type: 'tool_call', tool: { id: 'c1', name: 'bash', arguments: '{}' } }),
        e('w1', { type: 'tool_result', id: 'c1', content: 'ok', isError: true }),
        e('w1', { type: 'text_delta', content: 'bye' }),
      ]),
      'a1',
    );
    expect(w.transcript).toEqual([
      { kind: 'text', text: 'hello' },
      { kind: 'tool', id: 'c1', name: 'bash', args: '{}', result: 'ok', isError: true },
      { kind: 'text', text: 'bye' },
    ]);
  });

  it('returns the same reference for unknown sessions and workers', () => {
    const d = run([started(1)]);
    expect(reduceEvent(d, e('nope', { type: 'text_delta', content: 'x' }), 1)).toBe(d);
    expect(reduceEvent(d, e(P, { type: 'agent_activity', agentId: 'zz', kind: 'text', summary: 's' }), 1)).toBe(d);
    expect(reduceEvent(d, e(P, { type: 'status_update', message: 'm' }), 1)).toBe(d);
  });

  it.each(['done', 'failed', 'cancelled', 'timed_out'] as const)('agent_finished -> %s', (status) => {
    const usage = { inputTokens: 5, outputTokens: 2 };
    const w = worker(
      run([
        started(1),
        e(P, { type: 'agent_finished', agentId: 'a1', status, summary: 'sum', usage, costUsd: 0.5, elapsedMs: 42 }),
      ]),
      'a1',
    );
    expect(w).toMatchObject({ status, summary: 'sum', usage, costUsd: 0.5, elapsedMs: 42 });
  });

  it('records cost_update', () => {
    const d = run([e(P, { type: 'cost_update', orchestratorUsd: 1, workersUsd: 2, savedEstimateUsd: null })]);
    expect(d.sessions[P].cost).toEqual({ orchestratorUsd: 1, workersUsd: 2, savedEstimateUsd: null });
  });
});

describe('hydrateSession', () => {
  const agent = (over: Partial<AgentSummary> = {}): AgentSummary => ({
    agentId: 'a1',
    parentSessionId: P,
    sessionId: 'w1',
    role: 'code',
    model: 'm',
    task: 't',
    status: 'running',
    elapsedMs: 300,
    ...over,
  });

  it('computes startedAtMs and preserves the transcript', () => {
    let d = run([started(1), e('w1', { type: 'text_delta', content: 'hi' })]);
    d = hydrateSession(d, P, [agent()], 5000);
    expect(worker(d, 'a1').transcript).toEqual([{ kind: 'text', text: 'hi' }]);
    expect(worker(d, 'a1').startedAtMs).toBe(1000); // kept from the live event
    const fresh = hydrateSession(empty, P, [agent(), agent({ agentId: 'a2', sessionId: 'w2', status: 'done' })], 5000);
    expect(worker(fresh, 'a1')).toMatchObject({ startedAtMs: 4700, elapsedMs: null });
    expect(worker(fresh, 'a2')).toMatchObject({ elapsedMs: 300, status: 'done' });
    expect(fresh.workerIndex.w2).toEqual({ parent: P, agentId: 'a2' });
  });
});

describe('buildOrchestratorOverride profiles', () => {
  it('an on override keeps the persisted workerProfiles intact', () => {
    const workerProfiles = { tester: { role: 'code' as const, prompt: 'Run tests.' } };
    const o = buildOrchestratorOverride('on', 'm', { maxConcurrent: 2, workerProfiles });
    expect(o).toMatchObject({ enabled: true, maxConcurrent: 2, defaultWorkerModel: 'm', workerProfiles });
  });
});

describe('buildOrchestratorOverride', () => {
  it('maps each mode', () => {
    expect(buildOrchestratorOverride('auto', 'x')).toBeUndefined();
    expect(buildOrchestratorOverride('off', 'x')).toEqual({ enabled: false });
    expect(buildOrchestratorOverride('on', ' ')).toEqual({ enabled: true });
    expect(buildOrchestratorOverride('on', ' fast ')).toEqual({ enabled: true, defaultWorkerModel: 'fast' });
    expect(
      buildOrchestratorOverride('on', '', { enabled: false, maxConcurrent: 2, workerTimeoutSecs: 120 }),
    ).toEqual({ enabled: true, maxConcurrent: 2, workerTimeoutSecs: 120 });
  });
});
