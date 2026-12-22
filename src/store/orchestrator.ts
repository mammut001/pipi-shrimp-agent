/**
 * Orchestrator mode: the worker agents a main agent spawned, what each is doing, and the running
 * cost split. Fed by every core event (see store/app.ts); read by the agents panel. Keyed by the
 * PARENT session id. Whether the mode is on is the core's persisted `orchestrator` config, shared
 * with the CLI (`/orchestrate on|off`).
 */
import { create } from 'zustand';

import type {
  AgentActivityKind,
  AgentRole,
  AgentStatus,
  AgentSummary,
  CoreEvent,
  OrchestratorConfig,
  RiskLevel,
  TokenUsageWire,
  ToolCallInfo,
} from '@/core/protocol';
import { roleLabel } from '@/lib/format';

const DESTRUCTIVE = '⚠ destructive:';

const MAX_ACTIVITY = 60;
const MAX_TRANSCRIPT = 200;
const MAX_TEXT_CHARS = 20_000;
/** Past the cap, a delta is appended; the block is rebuilt only once this fills. */
const TEXT_CLIP_SLACK = 4_000;
const TEXT_HEAD_CHARS = 80;
const TEXT_CUT_MARKER = '[earlier text cut]\n';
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
  /** Pending destructive warning for this worker's next permission request. */
  destructive?: string | null;
}

export interface WorkerPermission {
  requestId: string;
  tool: ToolCallInfo;
  risk: RiskLevel;
  destructive: string | null;
  scope: string | null;
  agentId: string;
  /** Display name of the asking worker (profile name, or role label). */
  worker: string;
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
  /** Queued permission requests from workers of this session (FIFO). */
  pendingPermissions?: WorkerPermission[];
}

export interface OrchestratorData {
  sessions: Record<string, OrchSession>;
  /** agentSessionId -> where a worker's own events belong. */
  workerIndex: Record<string, { parent: string; agentId: string }>;
}

const clip = (s: string, n: number) => (s.length > n ? `${s.slice(0, n)}…` : s);

function appendWorkerText(prev: string, delta: string): string {
  const next = prev + delta;
  if (next.length <= MAX_TEXT_CHARS + TEXT_CLIP_SLACK) return next;
  const markerAt = next.indexOf(TEXT_CUT_MARKER);
  let headEnd = markerAt >= 0 && markerAt <= TEXT_HEAD_CHARS ? markerAt : TEXT_HEAD_CHARS;
  const cHead = next.charCodeAt(headEnd - 1);
  if (cHead >= 0xd800 && cHead <= 0xdbff) headEnd -= 1;
  const head = next.slice(0, headEnd);
  const budget = Math.max(0, MAX_TEXT_CHARS - head.length - TEXT_CUT_MARKER.length);
  let tailStart = Math.max(headEnd, next.length - budget);
  const cTail = next.charCodeAt(tailStart);
  if (cTail >= 0xdc00 && cTail <= 0xdfff) tailStart += 1;
  return head + TEXT_CUT_MARKER + next.slice(tailStart);
}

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
        destructive: null,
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
    case 'agent_finished': {
      const session = data.sessions[e.sessionId];
      const worker = session?.workers[e.agentId];
      if (!session || !worker) return data;
      const prev = session.pendingPermissions;
      const pendingPermissions = prev?.some((p) => p.agentId === e.agentId)
        ? prev.filter((p) => p.agentId !== e.agentId)
        : prev;
      return {
        ...data,
        sessions: {
          ...data.sessions,
          [e.sessionId]: {
            ...session,
            ...(pendingPermissions !== undefined ? { pendingPermissions } : {}),
            workers: {
              ...session.workers,
              [e.agentId]: {
                ...worker,
                status: e.status,
                summary: e.summary,
                usage: e.usage,
                costUsd: e.costUsd,
                elapsedMs: e.elapsedMs,
                destructive: null,
              },
            },
          },
        },
      };
    }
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
            return {
              ...w,
              transcript: [...t.slice(0, -1), { kind: 'text' as const, text: appendWorkerText(last.text, e.content) }],
            };
          }
          return {
            ...w,
            transcript: [...t, { kind: 'text' as const, text: appendWorkerText('', e.content) }].slice(-MAX_TRANSCRIPT),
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
    case 'status_update': {
      const idx = data.workerIndex[e.sessionId];
      if (!idx || !e.message.startsWith(DESTRUCTIVE)) return data;
      const msg = e.message.slice(DESTRUCTIVE.length).trim();
      return withWorker(data, idx.parent, idx.agentId, (w) => ({ ...w, destructive: msg }));
    }
    case 'permission_request': {
      const idx = data.workerIndex[e.sessionId];
      if (!idx) return data;
      const session = data.sessions[idx.parent];
      const worker = session?.workers[idx.agentId];
      if (!session || !worker) return data;
      const prev = session.pendingPermissions ?? [];
      if (prev.some((p) => p.requestId === e.requestId)) return data;
      const req: WorkerPermission = {
        requestId: e.requestId,
        tool: e.tool,
        risk: e.risk,
        destructive: worker.destructive ?? null,
        scope: e.suggestedScope ?? null,
        agentId: idx.agentId,
        worker: worker.profile || roleLabel(worker.role),
      };
      return {
        ...data,
        sessions: {
          ...data.sessions,
          [idx.parent]: {
            ...session,
            pendingPermissions: [...prev, req],
            workers: { ...session.workers, [idx.agentId]: { ...worker, destructive: null } },
          },
        },
      };
    }
    case 'turn_complete':
    case 'error': {
      const idx = data.workerIndex[e.sessionId];
      if (idx) {
        const session = data.sessions[idx.parent];
        const worker = session?.workers[idx.agentId];
        if (!session || !worker) return data;
        const prev = session.pendingPermissions;
        const pendingPermissions = prev?.some((p) => p.agentId === idx.agentId)
          ? prev.filter((p) => p.agentId !== idx.agentId)
          : prev;
        if (pendingPermissions === prev && !worker.destructive) return data;
        return {
          ...data,
          sessions: {
            ...data.sessions,
            [idx.parent]: {
              ...session,
              ...(pendingPermissions !== undefined ? { pendingPermissions } : {}),
              workers: { ...session.workers, [idx.agentId]: { ...worker, destructive: null } },
            },
          },
        };
      }
      // Workers outlive the turn that started them: their questions stay. Only when the core is
      // gone (synthetic error, seq -1) is nobody left to answer.
      const session = data.sessions[e.sessionId];
      if (e.type !== 'error' || e.seq !== -1 || !session?.pendingPermissions?.length) return data;
      return {
        ...data,
        sessions: {
          ...data.sessions,
          [e.sessionId]: { ...session, pendingPermissions: [] },
        },
      };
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

export interface Selected {
  coreSessionId: string;
  agentId: string;
}

interface OrchestratorState extends OrchestratorData {
  /** The worker whose details are open. */
  selected: Selected | null;
  /** The core's persisted `orchestrator` config; null until loaded. */
  orchestratorConfig: OrchestratorConfig | null;

  applyEvent: (e: CoreEvent) => void;
  hydrate: (coreSessionId: string, agents: AgentSummary[]) => void;
  dismissPermission: (coreSessionId: string, requestId: string) => void;
  select: (sel: Selected | null) => void;
  setOrchestratorConfig: (config: OrchestratorConfig | null) => void;
  reset: () => void;
}

export const useOrchestratorStore = create<OrchestratorState>((set, get) => ({
  sessions: {},
  workerIndex: {},
  selected: null,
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
  dismissPermission: (coreSessionId, requestId) => {
    const { sessions } = get();
    const session = sessions[coreSessionId];
    if (!session?.pendingPermissions?.some((p) => p.requestId === requestId)) return;
    set({
      sessions: {
        ...sessions,
        [coreSessionId]: {
          ...session,
          pendingPermissions: session.pendingPermissions.filter((p) => p.requestId !== requestId),
        },
      },
    });
  },
  select: (selected) => set({ selected }),
  setOrchestratorConfig: (orchestratorConfig) => set({ orchestratorConfig }),
  reset: () => set({ sessions: {}, workerIndex: {}, selected: null }),
}));

/** Workers of a session in spawn order. */
export function orderedWorkers(session: OrchSession | null): OrchWorker[] {
  if (!session) return [];
  return session.order.map((id) => session.workers[id]).filter(Boolean);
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

/** Orchestrator mode is on (the persisted config, shared with the CLI). */
export const orchestratorOn = (config: OrchestratorConfig | null): boolean => config?.enabled === true;
