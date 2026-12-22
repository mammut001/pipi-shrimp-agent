import type { AgentSummary, CoreEvent } from '@/core/protocol';
import {
  hydrateSession,
  orderedWorkers,
  reduceEvent,
  type OrchestratorData,
} from '@/store/orchestrator';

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

  it('keeps the tail of a long text block so later deltas still show', () => {
    const head = 'HEAD-start.';
    const mid = 'm'.repeat(30_000);
    const end = 'TAIL-END';
    let d = run([
      started(1),
      e('w1', { type: 'text_delta', content: head }),
      e('w1', { type: 'text_delta', content: mid }),
      e('w1', { type: 'text_delta', content: end }),
    ]);
    const textOf = () => {
      const item = worker(d, 'a1').transcript[0];
      if (item.kind !== 'text') throw new Error('expected a text block');
      return item.text;
    };
    const text = textOf();
    expect(text.startsWith(head)).toBe(true);
    expect(text).toContain('earlier text cut');
    expect(text.endsWith(end)).toBe(true);
    expect(text.length).toBeLessThanOrEqual(20_000 + 4_000);
    expect(text.length).toBeLessThan(head.length + mid.length + end.length);
    for (let i = 0; i < 30; i++) d = reduceEvent(d, e('w1', { type: 'text_delta', content: `+${i}` }), 1000);
    expect(textOf().endsWith('+29')).toBe(true);
  });

  it('does not split an emoji when cutting a long text block', () => {
    const emoji = '🙂';
    const big = `x${emoji.repeat(15_000)}END`;
    const item = worker(run([started(1), e('w1', { type: 'text_delta', content: big })]), 'a1').transcript[0];
    expect(item.kind).toBe('text');
    if (item.kind !== 'text') return;
    expect(item.text.startsWith('x')).toBe(true);
    expect(item.text.endsWith('END')).toBe(true);
    expect(item.text).toContain('earlier text cut');
    expect(item.text.length).toBeLessThan(big.length);
    for (let i = 0; i < item.text.length; i++) {
      const c = item.text.charCodeAt(i);
      if (c >= 0xd800 && c <= 0xdbff) {
        const next = item.text.charCodeAt(i + 1);
        expect(next).toBeGreaterThanOrEqual(0xdc00);
        expect(next).toBeLessThanOrEqual(0xdfff);
        i += 1;
      } else if (c >= 0xdc00 && c <= 0xdfff) {
        throw new Error('lone low surrogate');
      }
    }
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

  describe('worker permission requests', () => {
    const perm = (workerSession: string, requestId: string) =>
      e(workerSession, {
        type: 'permission_request',
        requestId,
        tool: { id: `c-${requestId}`, name: 'bash', arguments: '{"command":"rm -rf build"}' },
        risk: 'high',
        suggestedScope: 'bash',
      });
    const queued = (d: OrchestratorData) => d.sessions[P].pendingPermissions?.map((p) => p.requestId);

    it('queues it with the worker name and the destructive warning before it', () => {
      const d = run([
        started(1),
        e('w1', { type: 'status_update', message: '⚠ destructive: rm -rf build' }),
        perm('w1', 'p1'),
      ]);
      expect(d.sessions[P].pendingPermissions).toEqual([
        {
          requestId: 'p1',
          tool: { id: 'c-p1', name: 'bash', arguments: '{"command":"rm -rf build"}' },
          risk: 'high',
          destructive: 'rm -rf build',
          scope: 'bash',
          agentId: 'a1',
          worker: 'explore',
        },
      ]);
      expect(worker(d, 'a1').destructive).toBeNull(); // used up by the question
    });

    it('names a profiled worker by its profile', () => {
      const d = run([
        e(P, {
          type: 'agent_started',
          agentId: 'a1',
          parentSessionId: P,
          agentSessionId: 'w1',
          role: 'review',
          profile: 'tester',
          model: 'm',
          task: 't',
        }),
        perm('w1', 'p1'),
      ]);
      expect(d.sessions[P].pendingPermissions?.[0]).toMatchObject({ worker: 'tester', destructive: null });
    });

    it('keeps them in arrival order, one per id', () => {
      const d = run([started(1), started(2), perm('w2', 'p2'), perm('w1', 'p1')]);
      expect(queued(d)).toEqual(['p2', 'p1']);
      expect(reduceEvent(d, perm('w1', 'p1'), 1000)).toBe(d); // the same request twice
    });

    it("agent_finished drops that worker's question, not another worker's", () => {
      const d = run([
        started(1),
        started(2),
        perm('w1', 'p1'),
        perm('w2', 'p2'),
        e(P, { type: 'agent_finished', agentId: 'a1', status: 'done', summary: '', usage: null, costUsd: null, elapsedMs: 1 }),
      ]);
      expect(queued(d)).toEqual(['p2']);
    });

    it("the parent's turn_complete does not drop them: workers outlive the turn", () => {
      const d = run([started(1), perm('w1', 'p1'), e(P, { type: 'turn_complete' })]);
      expect(queued(d)).toEqual(['p1']);
    });

    it('a synthetic core-lost error (seq -1) clears them: nobody is left to answer', () => {
      const d = run([started(1), perm('w1', 'p1'), e(P, { type: 'error', error: 'core exited', seq: -1 })]);
      expect(d.sessions[P].pendingPermissions).toEqual([]);
    });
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
