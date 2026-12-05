/**
 * Replays a capture of the REAL Rust core (`pipishrimp run --orchestrate --json` against a fake
 * model server; regenerate with tools/gen-orchestrator-wire.sh) through the desktop reducer.
 */
import * as fs from 'fs';
import * as path from 'path';

import { reduceEvent, type OrchestratorData } from '@/store/orchestratorStore';
import type { CoreEvent } from '../protocol';

const dir = __dirname;
const events: CoreEvent[] = fs
  .readFileSync(path.join(dir, 'fixtures/orchestrator-wire.jsonl'), 'utf8')
  .split('\n')
  .filter((l) => l.trim())
  .map((l) => JSON.parse(l) as CoreEvent);

/** Event type names declared in the CoreEventBody union of protocol.ts. */
function knownTypes(): Set<string> {
  const src = fs.readFileSync(path.join(dir, '../protocol.ts'), 'utf8');
  const body = src.slice(src.indexOf('export type CoreEventBody'), src.indexOf('export type CoreEvent ='));
  return new Set([...body.matchAll(/type: '([a-z_]+)'/g)].map((m) => m[1]));
}

function replay(): OrchestratorData {
  let data: OrchestratorData = { sessions: {}, workerIndex: {} };
  for (const e of events) data = reduceEvent(data, e, 1000);
  return data;
}

describe('orchestrator wire replay (real core capture)', () => {
  const started = events.filter((e) => e.type === 'agent_started');
  const parent = started[0].sessionId;

  it('only contains event types the TS union knows, incl. the four orchestrator ones', () => {
    const known = knownTypes();
    const seen = new Set(events.map((e) => e.type));
    for (const t of seen) expect(known).toContain(t);
    for (const t of ['agent_started', 'agent_activity', 'agent_finished', 'cost_update']) {
      expect(seen).toContain(t);
    }
  });

  it('envelope facts the desktop relies on', () => {
    expect(started).toHaveLength(3);
    for (const e of started) {
      if (e.type !== 'agent_started') continue;
      expect(e.sessionId).toBe(e.parentSessionId);
      expect(e.turnId).toEqual(expect.any(String));
      expect(e.agentSessionId).not.toBe(e.parentSessionId);
    }
    for (const t of ['agent_activity', 'agent_finished', 'cost_update']) {
      const list = events.filter((e) => e.type === t);
      expect(list.length).toBeGreaterThan(0);
      for (const e of list) {
        expect(e.turnId).toBeNull();
        expect(e.sessionId).toBe(parent);
      }
    }
  });

  it('creates workers with role, model and task from the real events', () => {
    const s = replay().sessions[parent];
    expect(s.order).toEqual(['a1', 'a2', 'a3']);
    expect(s.workers.a1).toMatchObject({ role: 'general', model: 'fake-model' });
    expect(s.workers.a1.task).toContain('ECHO');
    expect(s.workers.a2).toMatchObject({ role: 'review', model: 'fake-model' });
    expect(s.workers.a3).toMatchObject({ role: 'explore', model: 'fake-model' });
    expect(s.workers.a3.task).toContain('FAIL');
    expect(s.workers.a1.activity[0]).toEqual({ kind: 'status', summary: 'started' });
  });

  it('routes each worker session text and tool events into its own transcript', () => {
    const s = replay().sessions[parent];
    const t1 = s.workers.a1.transcript;
    expect(t1.map((i) => i.kind)).toEqual(['text', 'tool', 'text']);
    const tool = t1[1];
    expect(tool).toMatchObject({ kind: 'tool', name: 'execute_command', isError: false });
    expect(tool.kind === 'tool' && tool.args).toContain('echo hi');
    expect(tool.kind === 'tool' && tool.result).toEqual(expect.any(String));
    // Text deltas of one worker never bleed into another.
    expect(t1[0]).toEqual({ kind: 'text', text: 'Running it.' });
    expect(s.workers.a2.transcript).toEqual([{ kind: 'text', text: 'Done: all good.' }]);
    expect(s.workers.a3.transcript).toEqual([]);
    // The parent's own tool results (spawn_agent / wait_agents) are not worker transcript.
    expect(JSON.stringify(s)).not.toContain('Delegating');
  });

  it('ends with the real statuses and typed usage/cost fields', () => {
    const s = replay().sessions[parent];
    expect(s.workers.a1.status).toBe('done');
    expect(s.workers.a2.status).toBe('done');
    expect(s.workers.a3.status).toBe('failed');
    expect(s.workers.a3.summary).toContain('Worker failed');
    // A worker that failed before any usage was reported: usage null, not absent.
    expect(s.workers.a3.usage).toBeNull();
    expect(s.workers.a1.usage).toEqual({ inputTokens: 700, outputTokens: 16, model: 'fake-model' });
    // Unknown model price: the core reports cost as null (never zero), and the reducer keeps it.
    for (const w of Object.values(s.workers)) {
      expect(w.costUsd).toBeNull();
      expect(w.elapsedMs).toEqual(expect.any(Number));
    }
    const fin = events.filter((e) => e.type === 'agent_finished');
    for (const e of fin) {
      expect(e).toHaveProperty('usage');
      expect(e).toHaveProperty('costUsd');
    }
  });

  it('keeps the cost split from the last cost_update', () => {
    const s = replay().sessions[parent];
    expect(s.cost).toEqual({ orchestratorUsd: 0, workersUsd: 0, savedEstimateUsd: null });
    for (const e of events) {
      if (e.type !== 'cost_update') continue;
      expect(typeof e.orchestratorUsd).toBe('number');
      expect(typeof e.workersUsd).toBe('number');
      expect(e.savedEstimateUsd === null || typeof e.savedEstimateUsd === 'number').toBe(true);
    }
  });
});
