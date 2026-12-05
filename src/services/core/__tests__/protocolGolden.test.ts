import * as fs from 'fs';
import * as path from 'path';
import { adaptCoreEvent } from '../coreEventAdapter';
import type { CoreEvent } from '../protocol';

const doc = fs.readFileSync(
  path.resolve(__dirname, '../../../../docs/design/core-protocol.md'),
  'utf8',
);

/** Required fields per event type (mirrors the Rust golden tests). */
const REQUIRED: Record<string, string[]> = {
  text_delta: ['content'],
  reasoning_delta: ['content'],
  tool_call: ['tool'],
  tool_result: ['id', 'content', 'isError'],
  tools_cancelled: ['tools', 'reason'],
  status_update: ['message'],
  permission_request: ['requestId', 'tool', 'risk'],
  completion_update: ['state'],
  turn_complete: [],
  error: ['error'],
  agent_started: ['agentId', 'parentSessionId', 'agentSessionId', 'role', 'model', 'task'],
  agent_activity: ['agentId', 'kind', 'summary'],
  agent_finished: ['agentId', 'status', 'summary', 'elapsedMs'],
  cost_update: ['orchestratorUsd', 'workersUsd'],
};

function extractJsonObjects(text: string): unknown[] {
  const out: unknown[] = [];
  const codeSpans = text.match(/`(\{[^`]*\})`/g) ?? [];
  const lines = text.split('\n').filter((l) => l.trim().startsWith('{'));
  for (const raw of [...codeSpans.map((s) => s.slice(1, -1)), ...lines]) {
    try {
      out.push(JSON.parse(raw));
    } catch {
      // not a complete JSON sample (placeholders like ...SessionSummary...)
    }
  }
  return out;
}

describe('core-protocol.md golden samples', () => {
  const samples = extractJsonObjects(doc) as Array<Record<string, any>>;
  const events = samples.filter(
    (s) => typeof s.type === 'string' && typeof s.seq === 'number' && 'sessionId' in s,
  );

  it('finds every documented event type', () => {
    const seen = new Set(events.map((e) => e.type));
    for (const t of Object.keys(REQUIRED)) expect(seen).toContain(t);
  });

  it('every event sample has the required camelCase fields and adapts cleanly', () => {
    for (const e of events) {
      expect(typeof e.sessionId).toBe('string');
      expect(e.turnId === null || typeof e.turnId === 'string').toBe(true);
      for (const f of REQUIRED[e.type] ?? []) expect(e).toHaveProperty(f);
      expect(() => adaptCoreEvent(e as CoreEvent)).not.toThrow();
    }
  });

  it('result samples keep the documented shapes', () => {
    const find = (pred: (s: Record<string, any>) => boolean) => samples.find(pred);
    const resultOf = (pred: (r: Record<string, any>) => boolean) =>
      (samples as any[]).map((s) => s.result).find((r) => r && pred(r));
    expect(resultOf((r) => 'coreVersion' in r && 'protocolVersion' in r)).toBeTruthy();
    expect(resultOf((r) => 'turnId' in r && Object.keys(r).length === 1)).toBeTruthy();
    expect(resultOf((r) => typeof r.cancelled === 'boolean')).toBeTruthy();
    expect(resultOf((r) => Array.isArray(r.events) && typeof r.truncated === 'boolean')).toBeTruthy();
    expect(resultOf((r) => 'state' in r && 'sessionId' in r && 'turnId' in r)).toBeTruthy();
    expect(resultOf((r) => Array.isArray(r.sessions))).toBeTruthy();
    expect(find((s) => s.method === 'initialize' && s.params?.protocolVersion === 1)).toBeTruthy();
    expect(
      resultOf((r) => 'maxProtocolVersion' in r && 'minProtocolVersion' in r && 'schemaVersion' in r),
    ).toBeTruthy();
    expect(find((s) => s.method === 'initialize' && s.params?.minProtocolVersion === 1)).toBeTruthy();
    expect(find((s) => s.method === 'models.list')).toBeTruthy();
    expect(resultOf((r) => Array.isArray(r.models) && typeof r.provider === 'string')).toBeTruthy();
  });
});
