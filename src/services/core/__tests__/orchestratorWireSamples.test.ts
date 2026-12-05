import * as fs from 'fs';
import * as path from 'path';
import { adaptCoreEvent } from '../coreEventAdapter';
import type {
  AgentSummary,
  CoreEvent,
  InitializeParams,
  InitializeResult,
  ModelsListResult,
  OrchestratorConfig,
  TokenUsageWire,
  TurnSendParams,
} from '../protocol';
import {
  hydrateSession,
  reduceEvent,
  type OrchestratorData,
} from '../../../store/orchestratorStore';

// The same "Wire samples (golden)" block pipishrimp-protocol/tests/golden_orchestrator.rs pins.
const doc = fs.readFileSync(
  path.resolve(__dirname, '../../../../docs/design/core-protocol.md'),
  'utf8',
);
const block = doc.split('```jsonl\n')[1]?.split('```')[0] ?? '';
const raw: Record<string, any> = {};
for (const line of block.split('\n').filter((l) => l.trim())) {
  const i = line.indexOf(' | ');
  raw[line.slice(0, i)] = JSON.parse(line.slice(i + 3));
}
const ev = (label: string) => raw[label] as CoreEvent;

const EMPTY: OrchestratorData = { sessions: {}, workerIndex: {} };
const run = (labels: string[], from = EMPTY) =>
  labels.reduce((d, l) => reduceEvent(d, ev(l), 1000), from);

describe('orchestrator wire samples (shared with Rust golden_orchestrator.rs)', () => {
  it('has every documented sample', () => {
    expect(Object.keys(raw)).toHaveLength(21);
  });

  it('turn.send carries systemPromptSuffix as a plain string', () => {
    const p: TurnSendParams = raw.turn_send_system_prompt_suffix;
    expect(p.systemPromptSuffix).toBe('## Persona\nBe brief.');
  });

  it('type-checks as the protocol types and adapts cleanly', () => {
    const started: CoreEvent = ev('agent_started');
    const summaries: AgentSummary[] = raw.agent_list_result.agents;
    const cfg: OrchestratorConfig = raw.turn_send_orchestrator.orchestrator;
    const usage: TokenUsageWire = raw.token_usage_cached;
    expect(started.type).toBe('agent_started');
    expect(summaries).toHaveLength(2);
    expect(cfg.workerModels?.explore).toBe('claude-haiku-5-5');
    expect(usage.cacheReadTokens).toBe(8);
    expect(raw.token_usage_plain).not.toHaveProperty('cacheReadTokens');
    for (const [label, e] of Object.entries(raw)) {
      if (e.type) expect(() => adaptCoreEvent(e as CoreEvent)).not.toThrow();
      if (e.type) {
        expect(typeof e.sessionId).toBe('string');
        expect(e.turnId === null || typeof e.turnId === 'string').toBe(true);
        expect(typeof e.seq).toBe('number');
      } else {
        expect(label).toBeTruthy();
      }
    }
  });

  it('agent_started creates the worker under the parent session', () => {
    const d = run(['agent_started']);
    const w = d.sessions.s1.workers.a1;
    expect(w).toMatchObject({
      agentSessionId: 's1-a1',
      role: 'explore',
      model: 'claude-haiku-5-5',
      task: 'find the auth entry points',
      status: 'running',
      elapsedMs: null,
      usage: null,
      costUsd: null,
      summary: null,
    });
    expect(d.sessions.s1.order).toEqual(['a1']);
    expect(d.workerIndex['s1-a1']).toEqual({ parent: 's1', agentId: 'a1' });
  });

  it('agent_activity of every kind is appended in order', () => {
    const d = run(['agent_started', 'agent_activity_text', 'agent_activity_tool', 'agent_activity_status']);
    const w = d.sessions.s1.workers.a1;
    expect(w.activity.map((a) => a.kind)).toEqual(['text', 'tool', 'status']);
    expect(w.activity[1].summary).toBe('grep_files auth');
    expect(w.lastActivity).toBe('queued');
  });

  it('agent_finished keeps usage, cacheReadTokens and costUsd, or explicit nulls', () => {
    let d = run(['agent_started', 'agent_finished_done']);
    const done = d.sessions.s1.workers.a1;
    expect(done).toMatchObject({ status: 'done', summary: '3 entry points', elapsedMs: 8200, costUsd: 0.0045 });
    expect(done.usage).toEqual({
      inputTokens: 2000,
      outputTokens: 500,
      model: 'claude-haiku-5-5',
      cacheReadTokens: 1500,
    });
    // The other finished samples belong to workers a2..a4: start them first.
    const start = (id: string) => ({ ...ev('agent_started'), agentId: id, agentSessionId: `s1-${id}` }) as CoreEvent;
    for (const id of ['a2', 'a3', 'a4']) d = reduceEvent(d, start(id), 1000);
    d = run(['agent_finished_failed', 'agent_finished_cancelled', 'agent_finished_timed_out'], d);
    const w = d.sessions.s1.workers;
    expect(w.a2).toMatchObject({ status: 'failed', usage: null, costUsd: null, elapsedMs: 300 });
    expect(w.a3).toMatchObject({ status: 'cancelled', costUsd: 0 });
    expect(w.a3.usage?.model).toBeNull();
    expect(w.a4).toMatchObject({ status: 'timed_out', costUsd: null, elapsedMs: 600000 });
    expect(w.a4.usage?.cacheReadTokens).toBeUndefined();
  });

  it('cost_update stores the split, null saved estimate included', () => {
    let d = run(['cost_update_saved']);
    expect(d.sessions.s1.cost).toEqual({ orchestratorUsd: 0.04, workersUsd: 0.0045, savedEstimateUsd: 0.0405 });
    d = run(['cost_update_unknown'], d);
    expect(d.sessions.s1.cost).toEqual({ orchestratorUsd: 0.04, workersUsd: 0, savedEstimateUsd: null });
  });

  it('profile flows from agent_started and agent.list into the worker', () => {
    expect(run(['agent_started_profile']).sessions.s1.workers.a5).toMatchObject({ role: 'code', profile: 'tester' });
    expect(run(['agent_started']).sessions.s1.workers.a1.profile).toBeNull();
    const d = hydrateSession(EMPTY, 's1', raw.agent_list_profile.agents, 5000);
    expect(d.sessions.s1.workers.a5.profile).toBe('tester');
    expect(hydrateSession(EMPTY, 's1', raw.agent_list_result.agents, 5000).sessions.s1.workers.a1.profile).toBeNull();
  });

  it('orchestrator_config_profiles keeps every profile field', () => {
    const c = raw.orchestrator_config_profiles;
    expect(Object.keys(c.workerProfiles)).toEqual(['runner', 'tester']);
    expect(c.workerProfiles.tester).toEqual({ role: 'code', model: 'claude-sonnet-5-5', prompt: 'Write and run unit tests.' });
  });

  it('agent.list result hydrates workers, null fields included', () => {
    const d = hydrateSession(EMPTY, 's1', raw.agent_list_result.agents, 5000);
    const { a1, a2 } = d.sessions.s1.workers;
    expect(a1).toMatchObject({ status: 'running', elapsedMs: null, lastActivity: 'edit_file a.rs', usage: null, costUsd: null });
    expect(a2).toMatchObject({ status: 'timed_out', elapsedMs: 600000, summary: 'timed out', costUsd: 0.01 });
    expect(d.workerIndex['s1-a2']).toEqual({ parent: 's1', agentId: 'a2' });
  });

  it('turn.send carries the orchestrator config with every camelCase field', () => {
    const p = raw.turn_send_orchestrator;
    expect(Object.keys(p.orchestrator).sort()).toEqual(
      [
        'autoContinue',
        'defaultWorkerModel',
        'enabled',
        'maxConcurrent',
        'orchestratorModel',
        'workerMaxToolRounds',
        'workerModels',
        'workerTimeoutSecs',
      ].sort(),
    );
  });

  it('initialize carries a version range and models.list returns ids', () => {
    const p: InitializeParams = raw.initialize_params_range;
    const r: InitializeResult = raw.initialize_result_range;
    const m: ModelsListResult = raw.models_list_result;
    expect([p.protocolVersion, p.minProtocolVersion]).toEqual([3, 1]);
    expect([r.protocolVersion, r.minProtocolVersion, r.maxProtocolVersion, r.schemaVersion]).toEqual([
      1, 1, 1, 8,
    ]);
    expect(m.provider).toBe('anthropic');
    expect(m.models).toHaveLength(2);
  });
});
