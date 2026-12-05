/**
 * Orchestrator mode state for the desktop: the worker agents a main agent spawned, what each is
 * doing, and the running cost split. Fed by `CoreClient.onEvent` (see
 * services/core/orchestratorFeed.ts); read by the orchestrator panel.
 *
 * Keyed by the PARENT core session id. `chatToCore` maps a TS chat session id to its core
 * session id (filled by coreChatRuntime when it binds a chat to a core session).
 */
import { create } from 'zustand';

import type {
  AgentActivityKind,
  AgentRole,
  AgentStatus,
  AgentSummary,
  CoreEvent,
  OrchestratorConfig,
  TokenUsageWire,
} from '@/services/core/protocol';

export type OrchestratorMode = 'auto' | 'on' | 'off';

export const MODE_STORAGE_KEY = 'pipishrimp.orchestratorMode';
export const WORKER_MODEL_STORAGE_KEY = 'pipishrimp.orchestratorWorkerModel';

const MAX_ACTIVITY = 60;
const MAX_TRANSCRIPT = 200;
const MAX_TEXT_CHARS = 20_000;
const MAX_TOOL_CHARS = 4_000;

export type TranscriptItem =
  | { kind: 'text'; text: string }
  | {
      kind: 'tool';
      id: string;
      name: string;
      args: string;
      result: string | null;
      isError: boolean;
    };

export interface ActivityLine {
  kind: AgentActivityKind;
  summary: string;
}

export interface OrchWorker {
  agentId: string;
  /** The worker's own session id (its text/tool events flow under it). */
  agentSessionId: string;
  role: AgentRole;
  /** User-defined worker profile name, when spawned with one; the role still drives the colour. */
  profile: string | null;
  model: string;
  task: string;
  status: AgentStatus;
  /** Client clock (ms) when the worker was seen starting; drives the live elapsed timer. */
  startedAtMs: number;
  /** Final elapsed time from the core; null while running. */
  elapsedMs: number | null;
  lastActivity: string | null;
  activity: ActivityLine[];
  transcript: TranscriptItem[];
  summary: string | null;
  usage: TokenUsageWire | null;
  costUsd: number | null;
}

export interface CostSplit {
  orchestratorUsd: number;
  workersUsd: number;
  savedEstimateUsd: number | null;
}

export interface OrchSession {
  coreSessionId: string;
  /** Agent ids in spawn order. */
  order: string[];
  workers: Record<string, OrchWorker>;
  cost: CostSplit | null;
}

export interface OrchestratorData {
  sessions: Record<string, OrchSession>;
  /** agentSessionId -> where a worker's own events belong. */
  workerIndex: Record<string, { parent: string; agentId: string }>;
}

const clip = (s: string, n: number) => (s.length > n ? `${s.slice(0, n)}…` : s);

export const isRunning = (w: Pick<OrchWorker, 'status'>) => w.status === 'running';

function withWorker(
  data: OrchestratorData,
  parent: string,
  agentId: string,
  fn: (w: OrchWorker) => OrchWorker,
): OrchestratorData {
  const session = data.sessions[parent];
  const worker = session?.workers[agentId];
  if (!session || !worker) return data;
  return {
    ...data,
    sessions: {
      ...data.sessions,
      [parent]: { ...session, workers: { ...session.workers, [agentId]: fn(worker) } },
    },
  };
}

function emptySession(coreSessionId: string): OrchSession {
  return { coreSessionId, order: [], workers: {}, cost: null };
}

/**
 * Pure reducer for one core event. Unknown events and events for unknown workers return `data`
 * unchanged (same reference), so callers can cheaply skip a store update.
 */
export function reduceEvent(data: OrchestratorData, e: CoreEvent, nowMs: number): OrchestratorData {
  switch (e.type) {
    case 'agent_started': {
      const parent = e.parentSessionId || e.sessionId;
      const session = data.sessions[parent] ?? emptySession(parent);
      const existing = session.workers[e.agentId];
      const worker: OrchWorker = {
        agentId: e.agentId,
        agentSessionId: e.agentSessionId,
        role: e.role,
        profile: e.profile ?? null,
        model: e.model,
        task: e.task,
        status: 'running',
        startedAtMs: existing?.startedAtMs ?? nowMs,
        elapsedMs: null,
        lastActivity: existing?.lastActivity ?? null,
        activity: existing?.activity ?? [],
        transcript: existing?.transcript ?? [],
        summary: null,
        usage: null,
        costUsd: null,
      };
      return {
        sessions: {
          ...data.sessions,
          [parent]: {
            ...session,
            order: existing ? session.order : [...session.order, e.agentId],
            workers: { ...session.workers, [e.agentId]: worker },
          },
        },
        workerIndex: {
          ...data.workerIndex,
          [e.agentSessionId]: { parent, agentId: e.agentId },
        },
      };
    }
    case 'agent_activity':
      return withWorker(data, e.sessionId, e.agentId, (w) => ({
        ...w,
        lastActivity: e.summary,
        activity: [...w.activity, { kind: e.kind, summary: e.summary }].slice(-MAX_ACTIVITY),
      }));
    case 'agent_finished':
      return withWorker(data, e.sessionId, e.agentId, (w) => ({
        ...w,
        status: e.status,
        summary: e.summary,
        usage: e.usage,
        costUsd: e.costUsd,
        elapsedMs: e.elapsedMs,
      }));
    case 'cost_update': {
      const session = data.sessions[e.sessionId] ?? emptySession(e.sessionId);
      return {
        ...data,
        sessions: {
          ...data.sessions,
          [e.sessionId]: {
            ...session,
            cost: {
              orchestratorUsd: e.orchestratorUsd,
              workersUsd: e.workersUsd,
              savedEstimateUsd: e.savedEstimateUsd,
            },
          },
        },
      };
    }
    // A worker's own events flow under its own session id.
    case 'text_delta':
    case 'tool_call':
    case 'tool_result': {
      const idx = data.workerIndex[e.sessionId];
      if (!idx) return data;
      return withWorker(data, idx.parent, idx.agentId, (w) => {
        const t = w.transcript;
        if (e.type === 'text_delta') {
          const last = t[t.length - 1];
          if (last && last.kind === 'text') {
            const text = clip(last.text + e.content, MAX_TEXT_CHARS);
            return { ...w, transcript: [...t.slice(0, -1), { kind: 'text', text }] };
          }
          return {
            ...w,
            transcript: [...t, { kind: 'text' as const, text: clip(e.content, MAX_TEXT_CHARS) }].slice(
              -MAX_TRANSCRIPT,
            ),
          };
        }
        if (e.type === 'tool_call') {
          return {
            ...w,
            transcript: [
              ...t,
              {
                kind: 'tool' as const,
                id: e.tool.id,
                name: e.tool.name,
                args: clip(e.tool.arguments, MAX_TOOL_CHARS),
                result: null,
                isError: false,
              },
            ].slice(-MAX_TRANSCRIPT),
          };
        }
        return {
          ...w,
          transcript: t.map((item) =>
            item.kind === 'tool' && item.id === e.id
              ? { ...item, result: clip(e.content, MAX_TOOL_CHARS), isError: e.isError }
              : item,
          ),
        };
      });
    }
    default:
      return data;
  }
}

/** Rebuild the workers of a session from `agent.list` (after a reload or reconnect). */
export function hydrateSession(
  data: OrchestratorData,
  coreSessionId: string,
  agents: AgentSummary[],
  nowMs: number,
): OrchestratorData {
  const session = data.sessions[coreSessionId] ?? emptySession(coreSessionId);
  const workers = { ...session.workers };
  const order = [...session.order];
  const workerIndex = { ...data.workerIndex };
  for (const a of agents) {
    const prev = workers[a.agentId];
    if (!prev) order.push(a.agentId);
    workers[a.agentId] = {
      agentId: a.agentId,
      agentSessionId: a.sessionId,
      role: a.role,
      profile: a.profile ?? null,
      model: a.model,
      task: a.task,
      status: a.status,
      startedAtMs: prev?.startedAtMs ?? nowMs - (a.elapsedMs ?? 0),
      elapsedMs: a.status === 'running' ? null : a.elapsedMs,
      lastActivity: a.lastActivity ?? prev?.lastActivity ?? null,
      activity: prev?.activity ?? [],
      transcript: prev?.transcript ?? [],
      summary: a.summary ?? prev?.summary ?? null,
      usage: a.usage ?? prev?.usage ?? null,
      costUsd: a.costUsd ?? prev?.costUsd ?? null,
    };
    workerIndex[a.sessionId] = { parent: coreSessionId, agentId: a.agentId };
  }
  return {
    sessions: { ...data.sessions, [coreSessionId]: { ...session, order, workers } },
    workerIndex,
  };
}

/** What `turn.send` should carry for the user's choice (see OrchestratorMode). */
export function buildOrchestratorOverride(
  mode: OrchestratorMode,
  workerModel: string,
  persisted?: Partial<OrchestratorConfig> | null,
): OrchestratorConfig | undefined {
  if (mode === 'auto') return undefined; // the core's persisted config decides
  if (mode === 'off') return { enabled: false };
  const wm = workerModel.trim();
  // The core replaces (not merges) the persisted config with a per-turn override,
  // so carry the persisted tuning along.
  return { ...(persisted ?? {}), enabled: true, ...(wm ? { defaultWorkerModel: wm } : {}) };
}

function readStored(key: string): string | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage.getItem(key) : null;
  } catch {
    return null;
  }
}

function writeStored(key: string, value: string): void {
  try {
    if (typeof localStorage !== 'undefined') localStorage.setItem(key, value);
  } catch {
    // storage unavailable
  }
}

function readMode(): OrchestratorMode {
  const v = readStored(MODE_STORAGE_KEY);
  return v === 'on' || v === 'off' ? v : 'auto';
}

export interface Selected {
  coreSessionId: string;
  agentId: string;
}

interface OrchestratorState extends OrchestratorData {
  /** TS chat session id -> core session id. */
  chatToCore: Record<string, string>;
  /** The worker whose drawer is open. */
  selected: Selected | null;
  mode: OrchestratorMode;
  workerModel: string;
  /** The core's persisted `orchestrator` config (read-only here); null until loaded. */
  orchestratorConfig: OrchestratorConfig | null;

  applyEvent: (e: CoreEvent) => void;
  hydrate: (coreSessionId: string, agents: AgentSummary[]) => void;
  linkChat: (tsSessionId: string, coreSessionId: string) => void;
  select: (sel: Selected | null) => void;
  setMode: (mode: OrchestratorMode) => void;
  setWorkerModel: (model: string) => void;
  setOrchestratorConfig: (config: OrchestratorConfig | null) => void;
  reset: () => void;
}

export const useOrchestratorStore = create<OrchestratorState>((set, get) => ({
  sessions: {},
  workerIndex: {},
  chatToCore: {},
  selected: null,
  mode: readMode(),
  workerModel: readStored(WORKER_MODEL_STORAGE_KEY) ?? '',
  orchestratorConfig: null,

  applyEvent: (e) => {
    const { sessions, workerIndex } = get();
    const next = reduceEvent({ sessions, workerIndex }, e, Date.now());
    if (next.sessions !== sessions || next.workerIndex !== workerIndex) {
      set({ sessions: next.sessions, workerIndex: next.workerIndex });
    }
  },
  hydrate: (coreSessionId, agents) => {
    const { sessions, workerIndex } = get();
    const next = hydrateSession({ sessions, workerIndex }, coreSessionId, agents, Date.now());
    set({ sessions: next.sessions, workerIndex: next.workerIndex });
  },
  linkChat: (tsSessionId, coreSessionId) => {
    if (get().chatToCore[tsSessionId] === coreSessionId) return;
    set({ chatToCore: { ...get().chatToCore, [tsSessionId]: coreSessionId } });
  },
  select: (selected) => set({ selected }),
  setMode: (mode) => {
    writeStored(MODE_STORAGE_KEY, mode);
    set({ mode });
  },
  setWorkerModel: (workerModel) => {
    writeStored(WORKER_MODEL_STORAGE_KEY, workerModel);
    set({ workerModel });
  },
  setOrchestratorConfig: (orchestratorConfig) => set({ orchestratorConfig }),
  reset: () =>
    set({ sessions: {}, workerIndex: {}, chatToCore: {}, selected: null }),
}));

/** The orchestrator session of a chat, or null while it has none. */
export function selectChatOrchestrator(
  s: Pick<OrchestratorState, 'sessions' | 'chatToCore'>,
  tsSessionId: string | null | undefined,
): OrchSession | null {
  if (!tsSessionId) return null;
  const core = s.chatToCore[tsSessionId];
  return core ? (s.sessions[core] ?? null) : null;
}

/** Workers of a session in spawn order. */
export function orderedWorkers(session: OrchSession | null): OrchWorker[] {
  if (!session) return [];
  return session.order.map((id) => session.workers[id]).filter(Boolean);
}

/** Best effort, never throws: reads the core's persisted orchestrator config (no secrets in it). */
export async function loadOrchestratorConfig(client: {
  getConfig(key: string): Promise<{ value: unknown }>;
}): Promise<void> {
  try {
    const v = (await client.getConfig('orchestrator')).value;
    if (v && typeof v === 'object') {
      useOrchestratorStore.getState().setOrchestratorConfig(v as OrchestratorConfig);
    }
  } catch {
    // no persisted config readable: the graph just shows the four roles
  }
}

export const ROLES: AgentRole[] = ['explore', 'code', 'review', 'general'];

/** One configured worker slot: a fixed role or a named profile. `model` null = inherit. */
export interface Slot {
  key: string;
  role: AgentRole;
  profile?: string;
  model: string | null;
}

/** The four roles in fixed order, then profiles alphabetically; model resolved like the core does. */
export function buildSlots(config: Partial<OrchestratorConfig> | null | undefined): Slot[] {
  const fallback = config?.defaultWorkerModel || null;
  const slots: Slot[] = ROLES.map((role) => ({
    key: role,
    role,
    model: config?.workerModels?.[role] || fallback,
  }));
  const profiles = Object.entries(config?.workerProfiles ?? {}).sort(([a], [b]) => a.localeCompare(b));
  for (const [name, p] of profiles) {
    if (!ROLES.includes(p.role) || ROLES.includes(name as AgentRole)) continue;
    slots.push({
      key: name,
      role: p.role,
      profile: name,
      model: p.model || config?.workerModels?.[p.role] || fallback,
    });
  }
  return slots;
}

export type GraphNode = { kind: 'live'; worker: OrchWorker } | { kind: 'ghost'; slot: Slot };

/**
 * Standby slots with the first worker of each slot taking its place; further workers of a slot
 * (and workers of an unknown profile) are appended in spawn order.
 */
export function mergeSlots(slots: Slot[], workers: OrchWorker[]): GraphNode[] {
  const taken = new Set<string>();
  const nodes: GraphNode[] = slots.map((slot) => {
    const w = workers.find((x) => !taken.has(x.agentId) && (x.profile ?? x.role) === slot.key);
    if (!w) return { kind: 'ghost', slot };
    taken.add(w.agentId);
    return { kind: 'live', worker: w };
  });
  for (const w of workers) if (!taken.has(w.agentId)) nodes.push({ kind: 'live', worker: w });
  return nodes;
}

/** Standby (ghost) nodes show only while orchestrator mode is on: explicitly, or 'auto' with the persisted config enabled. */
export function showsGhosts(mode: OrchestratorMode, config: OrchestratorConfig | null): boolean {
  return mode === 'on' || (mode === 'auto' && config?.enabled === true);
}

/** The graph shows with ghosts, or whenever workers exist. */
export function showsOrchestratorGraph(
  mode: OrchestratorMode,
  workerCount: number,
  config: OrchestratorConfig | null,
): boolean {
  return workerCount > 0 || showsGhosts(mode, config);
}
