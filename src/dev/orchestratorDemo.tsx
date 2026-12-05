/**
 * Dev-only harness: a fake window (chat column + 340px right panel hosting the orchestrator section) in a plain browser (no Tauri),
 * driven by a scripted player. Open /?orchestratorDemo=1 (&t=<ms> &select=agent-3 &frozen=1 &idle=1 &w=<window px> &models=error|slow).
 * Never imported by production code (src/main.tsx gates it on import.meta.env.DEV).
 */
import React, { useEffect } from 'react';
import ReactDOM from 'react-dom/client';

import { AppErrorBoundary } from '@/components/AppErrorBoundary';
import { OrchestratorChip, OrchestratorSection } from '@/components/orchestrator';
import { ChatUsageFooter } from '@/components/ChatUsageFooter';
import type { AgentRole, CoreEvent, CoreEventBody } from '@/services/core/protocol';
import { applySlotModel, setOrchestratorConfigApi } from '@/components/orchestrator/orchestratorConfigApi';
import type { OrchestratorConfig } from '@/services/core/protocol';
import { useOrchestratorStore } from '@/store/orchestratorStore';

const CHAT = 'demo-chat';
const CORE = 'core-demo';
const BASE_NOW = Date.UTC(2026, 0, 1, 12, 0, 0);
const TICK = 700;
const IDLE = 1000; // the default timeline starts as an idle graph (ghost nodes only)
const END = 17000 + IDLE;
const PERSISTED = { enabled: true, workerProfiles: { tester: { role: 'review', model: 'claude-haiku-x' } } } as const;

interface Spec { id: string; role: AgentRole; profile?: string; model: string; task: string; start: number; end: number | null; status?: 'done' | 'failed' | 'timed_out' }
const WORKERS: Spec[] = [
  { id: 'agent-1', role: 'explore', model: 'claude-haiku-4-5', task: 'Map the module layout of src/services and list the entry points', start: 0, end: 6000, status: 'done' },
  { id: 'agent-2', role: 'review', profile: 'tester', model: 'claude-sonnet-4-5', task: 'Review the retry logic in CoreClient for race conditions', start: 0, end: 8000, status: 'failed' },
  { id: 'agent-3', role: 'code', model: 'claude-sonnet-4-5', task: 'Implement the usage bar component and wire it into the footer', start: 0, end: null },
  { id: 'agent-4', role: 'general', model: 'claude-haiku-4-5', task: 'Summarize the changelog since the last release', start: 10000, end: 16000, status: 'timed_out' },
];
const sid = (id: string) => `w-${id.split('-')[1]}`;

interface Item { t: number; sessionId: string; body: CoreEventBody }

function buildTimeline(): CoreEvent[] {
  const items: Item[] = [];
  const add = (t: number, sessionId: string, body: CoreEventBody) => items.push({ t: t + IDLE, sessionId, body });
  for (const w of WORKERS) {
    add(w.start, CORE, { type: 'agent_started', agentId: w.id, parentSessionId: CORE, agentSessionId: sid(w.id), role: w.role, ...(w.profile ? { profile: w.profile } : {}), model: w.model, task: w.task });
    const last = w.end ?? END;
    let n = 0;
    for (let t = w.start + TICK; t < last; t += TICK, n++) {
      const tool = n % 3 === 1;
      add(t, CORE, { type: 'agent_activity', agentId: w.id, kind: tool ? 'tool' : 'text', summary: tool ? `read_file src/file${n}.ts` : `Thinking about step ${n + 1}` });
      if (tool) {
        add(t, sid(w.id), { type: 'tool_call', tool: { id: `${w.id}-t${n}`, name: 'read_file', arguments: JSON.stringify({ path: `src/file${n}.ts` }) } });
        add(t + 1, sid(w.id), { type: 'tool_result', id: `${w.id}-t${n}`, content: `export const value${n} = ${n};\n// 12 lines`, isError: w.id === 'agent-2' && n === 4 });
      } else {
        add(t, sid(w.id), { type: 'text_delta', content: `Step ${n + 1}: looking at the code and noting what matters. ` });
      }
    }
    if (w.end !== null) {
      const failed = w.status === 'failed';
      add(w.end, CORE, {
        type: 'agent_finished', agentId: w.id, status: w.status!,
        summary: failed ? 'Error: the review stopped after a tool returned an invalid response' : w.status === 'timed_out' ? 'Timed out before finishing the summary' : 'Found 4 entry points and 3 shared helpers; layout notes attached.',
        usage: { inputTokens: 18400 + n * 900, outputTokens: 2100 + n * 150, cacheReadTokens: failed ? 0 : 11200 + n * 600, model: w.model },
        costUsd: 0.0123 + n * 0.002, elapsedMs: w.end - w.start,
      });
    }
  }
  for (let t = 0, k = 0; t <= END; t += TICK, k++) {
    add(t, CORE, { type: 'cost_update', orchestratorUsd: 0.02 + k * 0.004, workersUsd: k * 0.006, savedEstimateUsd: k > 2 ? k * 0.005 : null });
  }
  items.sort((a, b) => a.t - b.t); // stable: keeps insertion order within a tick
  const seq: Record<string, number> = {};
  return items.map((i) => {
    seq[i.sessionId] = (seq[i.sessionId] ?? 0) + 1;
    return { sessionId: i.sessionId, turnId: i.sessionId === CORE ? null : `turn-${i.sessionId}`, seq: seq[i.sessionId], ...i.body } as CoreEvent;
  }).map((e, idx) => Object.assign(e, { __t: items[idx].t }));
}

const TIMELINE = buildTimeline();
const timeOf = (e: CoreEvent) => (e as unknown as { __t: number }).__t;

class Player {
  private vt = 0;
  private playing = false;
  private startPerf = 0;
  private idx = 0;
  private timer: ReturnType<typeof setInterval> | null = null;

  now = () => {
    const t = this.playing ? this.vt + (performance.now() - this.startPerf) : this.vt;
    return Math.min(t, END);
  };

  constructor() {
    Date.now = () => BASE_NOW + this.now();
  }

  private flush() {
    const t = this.now();
    const store = useOrchestratorStore.getState();
    while (this.idx < TIMELINE.length && timeOf(TIMELINE[this.idx]) <= t) store.applyEvent(TIMELINE[this.idx++]);
  }

  reset() {
    this.pause();
    this.vt = 0;
    this.idx = 0;
    const s = useOrchestratorStore.getState();
    s.reset();
    s.linkChat(CHAT, CORE);
    s.setMode('on');
    s.setOrchestratorConfig({ ...PERSISTED, workerProfiles: { tester: { ...PERSISTED.workerProfiles.tester } } });
  }

  seek(ms: number) {
    const wasPlaying = this.playing;
    this.reset();
    this.vt = Math.max(0, Math.min(ms, END));
    this.flush();
    if (wasPlaying) this.play();
  }

  play() {
    if (this.playing) return;
    this.playing = true;
    this.startPerf = performance.now();
    this.timer = setInterval(() => {
      this.flush();
      if (this.now() >= END) this.pause();
    }, 100);
  }

  pause() {
    if (!this.playing) return;
    this.vt = this.now();
    this.playing = false;
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    this.flush();
  }

  select(id: string | null) {
    useOrchestratorStore.getState().select(id ? { coreSessionId: CORE, agentId: id } : null);
  }
}

const LOREM = [
  'Can you split this refactor across a few workers and report back?',
  'Sure. I will have one worker map the modules, one write the component, and one review the retry logic.',
  'Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore.',
  'Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo.',
];

function Demo({ player, width }: { player: Player; width: number }) {
  useEffect(() => {
    (window as unknown as { __demo: unknown }).__demo = {
      play: () => player.play(),
      pause: () => player.pause(),
      reset: () => player.reset(),
      seek: (ms: number) => player.seek(ms),
      select: (id: string | null) => player.select(id),
    };
  }, [player]);
  return (
    <div className="flex min-h-screen items-center justify-center bg-[#f5f5f3] p-6">
      <div style={{ width }} className="flex h-[640px] max-w-full overflow-hidden rounded-[18px] bg-white shadow-[0_8px_24px_rgba(15,23,42,0.045)] ring-1 ring-[#e9e9e7]">
        <div className="flex min-w-0 flex-1 flex-col" data-testid="demo-chat-column">
          <div className="min-h-0 flex-1 space-y-3 overflow-y-auto p-5 text-sm text-[#2f251a]">
            {LOREM.map((l, i) => (
              <p key={i} className={i % 2 ? 'rounded-xl bg-[#f7f7f5] p-3' : 'ml-auto w-3/4 rounded-xl bg-[#eef6ff] p-3'}>{l}</p>
            ))}
          </div>
          <ChatUsageFooter input={184_300} output={6_420} cached={121_000} cost={0.1844} />
          <OrchestratorChip chatSessionId={CHAT} onOpen={() => undefined} />
        </div>
        <div className="w-[340px] shrink-0 overflow-y-auto border-l border-gray-200/60 bg-[#fbfbfd] pt-4" data-testid="demo-right-panel">
          <OrchestratorSection chatSessionId={CHAT} />
        </div>
      </div>
    </div>
  );
}

const FAKE_MODELS = ['claude-opus-x', 'claude-sonnet-x', 'claude-haiku-x', 'claude-sonnet-x-20260101', 'gpt-x-large', 'gpt-x-mini', 'gemini-x-pro', 'a-very-long-model-identifier-that-must-be-truncated-in-the-list-2026-01-01'];
const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Fake core API: an in-memory persisted config, small delays; ?models=error fails the list, ?models=slow takes 2s. */
function installFakeApi(mode: string | null) {
  let persisted: OrchestratorConfig = { ...PERSISTED, workerProfiles: { tester: { ...PERSISTED.workerProfiles.tester } } };
  setOrchestratorConfigApi({
    async loadModels() {
      await wait(mode === 'slow' ? 2000 : 300);
      return mode === 'error' ? { error: 'Core error (-32603): models endpoint returned 503' } : { models: FAKE_MODELS };
    },
    async saveSlotModel(slot, model) {
      await wait(400);
      persisted = applySlotModel(useOrchestratorStore.getState().orchestratorConfig ?? persisted, slot, model);
      useOrchestratorStore.getState().setOrchestratorConfig(persisted);
    },
  });
}

export function mountOrchestratorDemo(root: HTMLElement) {
  const q = new URLSearchParams(location.search);
  installFakeApi(q.get('models'));
  const player = new Player();
  player.reset();
  const t = Number(q.get('t'));
  const width = Number(q.get('w')) > 0 ? Number(q.get('w')) : 900;
  const idle = q.get('idle') === '1'; // mode on, a persisted profile, no workers: the standby graph only
  if (idle) {
    mountDemo(root, player, width);
    return;
  }
  if (q.get('t') !== null && Number.isFinite(t)) player.seek(t);
  const sel = q.get('select');
  if (sel) player.select(sel);
  if (q.get('frozen') !== '1') player.play();
  mountDemo(root, player, width);
}

function mountDemo(root: HTMLElement, player: Player, width: number) {
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <AppErrorBoundary>
        <Demo player={player} width={width} />
      </AppErrorBoundary>
    </React.StrictMode>,
  );
}
