/**
 * Replays a capture of a REAL orchestrated run (`pipishrimp run --orchestrate --json` against the real
 * model; paths sanitised) through the desktop reducer. Unlike orchestrator-wire.jsonl (fake model) it
 * has a named profile chosen by the model itself, real costs and prompt-cache reads.
 */
import * as fs from 'fs';
import * as path from 'path';

import { reduceEvent, orderedWorkers, type OrchestratorData } from '@/store/orchestratorStore';
import type { CoreEvent } from '../protocol';

const events: CoreEvent[] = fs
  .readFileSync(path.join(__dirname, 'fixtures/orchestrator-wire-real.jsonl'), 'utf8')
  .split('\n')
  .filter((l) => l.trim())
  .map((l) => JSON.parse(l) as CoreEvent);

function replay(): OrchestratorData {
  let data: OrchestratorData = { sessions: {}, workerIndex: {} };
  for (const e of events) data = reduceEvent(data, e, 1000);
  return data;
}

describe('orchestrator wire replay (real model capture)', () => {
  const data = replay();
  const parent = events.find((e) => e.type === 'agent_started')!.sessionId;
  const workers = orderedWorkers(data.sessions[parent]);

  it('the model chose a named profile for one worker and a plain role for the other', () => {
    expect(workers).toHaveLength(2);
    const tester = workers.find((w) => w.profile === 'tester');
    expect(tester).toMatchObject({ role: 'review', status: 'done' });
    const explorer = workers.find((w) => w.profile === null);
    expect(explorer).toMatchObject({ role: 'explore', status: 'done' });
  });

  it('real finish data lands as the reducer expects: usage with cache reads, costs, elapsed', () => {
    for (const w of workers) {
      expect(w.summary).toEqual(expect.any(String));
      expect(w.costUsd).toBeGreaterThan(0);
      expect(w.elapsedMs).toBeGreaterThan(0);
      expect(w.usage?.inputTokens).toBeGreaterThan(0);
      expect(w.usage?.cacheReadTokens ?? 0).toBeGreaterThan(0);
      expect(w.usage!.cacheReadTokens!).toBeLessThanOrEqual(w.usage!.inputTokens);
    }
  });

  it('the cost split is real (non-zero) and worker transcripts hold their own tool calls', () => {
    const cost = data.sessions[parent].cost!;
    expect(cost.orchestratorUsd).toBeGreaterThan(0);
    expect(cost.workersUsd).toBeGreaterThan(0);
    const toolNames = workers.flatMap((w) => w.transcript.filter((t) => t.kind === 'tool').map((t) => (t as { name: string }).name));
    expect(toolNames).toEqual(expect.arrayContaining(['execute_command', 'read_file']));
  });

  it('the turn totals carry cacheReadTokens as a subset of the input tokens', () => {
    const done = events.filter((e) => e.type === 'turn_complete').at(-1)!;
    if (done.type !== 'turn_complete') throw new Error('unreachable');
    const u = done.tokenUsage!;
    expect(u.cacheReadTokens ?? 0).toBeGreaterThan(0);
    expect(u.cacheReadTokens!).toBeLessThanOrEqual(u.inputTokens);
  });
});
