/**
 * The whole app state and its actions. The desktop is a display of the CLI core: sessions,
 * transcripts, the provider and the orchestrator config all come from `pipishrimp serve`; the
 * slash commands behave like the CLI's.
 */
import { create } from 'zustand';

import { CoreClient } from '@/core/CoreClient';
import { getHost, type Host } from '@/core/host';
import {
  ERROR_CODES,
  isTerminalEvent,
  type CoreEvent,
  type OrchestratorConfig,
  type PermissionDecision,
  type PermissionMode,
  type ProviderConfig,
  type SessionSummary,
} from '@/core/protocol';
import { CoreRpcError } from '@/core/Transport';
import { helpText, parseCommand, pluginCommandDefs, type PluginCommand } from '@/lib/commands';
import { formatTokens, formatUsd } from '@/lib/format';
import { firstPrompt, nextStep } from '@/lib/goal';
import { buildPriceTable, estimateCost, priceOf, type PriceTable } from '@/lib/pricing';
import {
  applyEvent,
  beginTurn,
  blocksFromHistory,
  giveBack,
  newChat,
  notice,
  returnQueued,
  turnReply,
  type Chat,
  type Queued,
} from '@/lib/transcript';
import { useOrchestratorStore } from './orchestrator';

export interface ProviderInfo {
  id: string;
  style: string;
  model: string | null;
  baseUrl: string | null;
}

export type Phase = 'starting' | 'ready' | 'no-provider' | 'error';

/** A chat that has no session yet: the session is created by its first message (nothing empty is left behind). */
export interface Draft {
  folder: string | null;
  chat: Chat;
  /** Tells drafts apart (they all share `DRAFT_ID`). */
  token: number;
}

export interface AppState {
  phase: Phase;
  error: string | null;
  provider: ProviderInfo | null;
  coreVersion: string | null;
  sessions: SessionSummary[];
  currentId: string | null;
  draft: Draft | null;
  chats: Record<string, Chat>;
  /** The model turns use; null = the provider's default. */
  model: string | null;
  permissionMode: PermissionMode;
  agentsOpen: boolean;
  settingsOpen: boolean;
  prices: PriceTable;
  /** Slash commands of enabled plugins (`pipishrimp plugin commands`). */
  pluginCommands: PluginCommand[];
}

const LAST_SESSION_KEY = 'pipishrimp.lastSession';
const LAST_FOLDER_KEY = 'pipishrimp.lastFolder';
const PERMISSION_KEY = 'pipishrimp.permissionMode';
const DRAFT_ID = '';

function stored(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function store(key: string, value: string | null): void {
  try {
    if (value === null) localStorage.removeItem(key);
    else localStorage.setItem(key, value);
  } catch {
    // storage unavailable
  }
}

function storedPermissionMode(): PermissionMode {
  const v = stored(PERMISSION_KEY);
  return v === 'ask' || v === 'deny' || v === 'allow-read-only' ? v : 'allow-all';
}

export const useApp = create<AppState>(() => ({
  phase: 'starting',
  error: null,
  provider: null,
  coreVersion: null,
  sessions: [],
  currentId: null,
  draft: null,
  chats: {},
  model: null,
  permissionMode: storedPermissionMode(),
  agentsOpen: false,
  settingsOpen: false,
  prices: new Map(),
  pluginCommands: [],
}));

const get = useApp.getState;
const set = useApp.setState;

// ---- core connection ----

let host: Host | null = null;
let client: CoreClient | null = null;
/** The provider with its key: memory only, never in the store, never logged. */
let providerWithKey: ProviderConfig | null = null;
let providerGeneration = -1;
/** The CLI's saved provider as last read, to notice `pipishrimp login` on a reload. */
let savedProvider: ProviderInfo | null = null;
/** Sends in progress: `stop` = Stop was pressed; `ended` = a turn of the session ended meanwhile. */
const sending = new Map<string, { stop: boolean; ended: boolean }>();

export function getClient(): CoreClient {
  if (!client) throw new Error('the core is not connected yet');
  return client;
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** The chat on screen (the draft when no session is open). */
export function currentChat(s: AppState = get()): Chat | null {
  if (s.currentId) return s.chats[s.currentId] ?? null;
  return s.draft?.chat ?? null;
}

export function currentSession(s: AppState = get()): SessionSummary | null {
  return s.sessions.find((x) => x.sessionId === s.currentId) ?? null;
}

function updateChat(sessionId: string, fn: (c: Chat) => Chat): void {
  if (sessionId === DRAFT_ID) {
    const d = get().draft;
    if (d) set({ draft: { ...d, chat: fn(d.chat) } });
    return;
  }
  const chat = get().chats[sessionId];
  if (chat) set({ chats: { ...get().chats, [sessionId]: fn(chat) } });
}

/** The chat something was started in, to report back to it after a wait. */
interface Origin {
  id: string;
  /** The draft's token when `id` is `DRAFT_ID`. */
  draft: number | null;
}

function originNow(): Origin {
  const { currentId, draft } = get();
  return { id: currentId ?? DRAFT_ID, draft: currentId ? null : (draft?.token ?? null) };
}

/** A notice for the chat it belongs to, whichever chat is open. A closed draft drops it. */
function say(to: Origin, text: string): void {
  if (to.id === DRAFT_ID && (get().draft?.token ?? null) !== to.draft) return;
  updateChat(to.id, (c) => notice(c, text));
}

// Text deltas arrive per token: apply them in batches, once per frame.
let queue: CoreEvent[] = [];
let flushScheduled = false;
function flush(): void {
  flushScheduled = false;
  const events = queue;
  queue = [];
  const chats = { ...get().chats };
  let changed = false;
  const ended: string[] = [];
  for (const e of events) {
    useOrchestratorStore.getState().applyEvent(e);
    const chat = chats[e.sessionId];
    if (!chat) continue;
    const next = applyEvent(chat, e);
    if (next !== chat) {
      chats[e.sessionId] = next;
      changed = true;
    }
    if (isTerminalEvent(e)) {
      const send = sending.get(e.sessionId);
      if (send) send.ended = true;
      else ended.push(e.sessionId);
    }
  }
  if (changed) set({ chats });
  // No sendTurn waits for these (the core started the turn itself): go on from here.
  for (const id of ended) void afterTurn(id);
}
function onCoreEvent(e: CoreEvent): void {
  queue.push(e);
  // A hidden window gets no frames, and the queue and the goal loop go on from the flush. A frame
  // may already be waiting, so this comes before the check.
  if (isTerminalEvent(e) || (typeof document !== 'undefined' && document.hidden)) setTimeout(flush, 0);
  if (flushScheduled) return;
  flushScheduled = true;
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(flush);
  else setTimeout(flush, 0);
}
/** Events from the client; the only synthetic ones (seq -1) end a turn that has no stream. */
function onClientEvent(e: CoreEvent): void {
  if (e.type !== 'error' || e.seq !== -1) return onCoreEvent(e);
  flush();
  // Events were lost: the next open reads the session again.
  synced.set(e.sessionId, STALE);
  const chat = get().chats[e.sessionId];
  if (!sending.has(e.sessionId) && chat?.busy && chat.turnId === e.turnId) return onCoreEvent(e);
  useOrchestratorStore.getState().applyEvent(e);
  // The send in progress keeps the chat: only forget the lost turn, or a refusal would stay busy.
  if (sending.has(e.sessionId)) {
    updateChat(e.sessionId, (c) => ({ ...c, turnId: c.turnId === e.turnId ? null : c.turnId, lastDoneTurnId: e.turnId }));
  }
}
/** Tests: apply queued events now. */
export const flushEvents = flush;

/** Read the CLI's saved provider (`pipishrimp config export`). */
async function loadProvider(): Promise<void> {
  const res = await host!.cli(['config', 'export']);
  let p: (ProviderConfig & { name?: string }) | null = null;
  if (res.ok) {
    try {
      p = JSON.parse(res.stdout) as ProviderConfig;
    } catch {
      p = null;
    }
  }
  if (!p?.id || !p.apiKey) {
    providerWithKey = null;
    set({
      provider: null,
      phase: 'no-provider',
      error: res.stderr.trim() || 'pipishrimp has no provider yet: run `pipishrimp login` in a terminal, then Retry.',
    });
    return;
  }
  providerWithKey = { id: p.id, style: p.style, baseUrl: p.baseUrl, model: p.model, apiKey: p.apiKey };
  providerGeneration = -1;
  const next = { id: p.id, style: p.style, model: p.model ?? null, baseUrl: p.baseUrl ?? null };
  const prev = savedProvider;
  savedProvider = next;
  // A model picked for the old provider must not go to the new one. An unchanged provider keeps
  // it: a model whose save failed lives only here.
  const changed = !!prev && (prev.id !== next.id || prev.baseUrl !== next.baseUrl || prev.model !== next.model);
  set({ provider: next, ...(changed ? { model: null } : {}) });
}

/** The core keeps the provider in memory: hand it over again after a (re)start. */
export async function ensureProvider(): Promise<void> {
  const c = getClient();
  await c.start();
  if (providerWithKey && providerGeneration !== c.generation) {
    await c.setProvider(providerWithKey);
    providerGeneration = c.generation;
  }
}

export async function loadOrchestratorConfig(): Promise<void> {
  try {
    const v = (await getClient().getConfig('orchestrator')).value;
    useOrchestratorStore.getState().setOrchestratorConfig(v && typeof v === 'object' ? (v as OrchestratorConfig) : null);
  } catch {
    // not readable: the panel shows the four roles
  }
}

/** The CLI's price table (`pipishrimp pricing export`) for the cost estimates. */
async function loadPrices(): Promise<void> {
  try {
    const r = await host!.cli(['pricing', 'export']);
    if (r.ok) set({ prices: buildPriceTable(JSON.parse(r.stdout)) });
  } catch {
    // no table: costs show as unknown
  }
}

/** The folder of the open chat (session or draft), if it has one. */
function currentFolder(): string | undefined {
  return currentSession()?.projectFolder ?? get().draft?.folder ?? undefined;
}

/**
 * Plugin slash commands for completion and /help (expanded by the CLI when sent). Listed in the
 * chat's folder: a project's own `.pipishrimp/commands` belong to it.
 */
async function loadPluginCommands(folder: string | undefined = currentFolder()): Promise<void> {
  try {
    const r = await host!.cli(['plugin', 'commands'], folder);
    if (r.ok) set({ pluginCommands: JSON.parse(r.stdout) as PluginCommand[] });
  } catch {
    // no list: plugin commands still work when typed
  }
}

let booting: Promise<void> | null = null;

/** Connect once (React's StrictMode mounts twice in development); `retry` connects again. */
export function boot(injected?: { host: Host }): Promise<void> {
  booting ??= connect(injected);
  return booting;
}

async function connect(injected?: { host: Host }): Promise<void> {
  try {
    host = injected?.host ?? host ?? (await getHost());
    if (!client) {
      client = new CoreClient(host.transport, { client: 'desktop' });
      client.onEvent(onClientEvent);
    }
    await loadProvider();
    const info = await client.start();
    set({ coreVersion: info.coreVersion });
    await ensureProvider();
    if (get().phase === 'starting') set({ phase: 'ready', error: null });
    await refreshSessions();
    void loadOrchestratorConfig();
    void loadPrices();
    void loadPluginCommands();
    // A retry keeps the chat on screen; the stored keys are for the first boot.
    const { draft, currentId, sessions } = get();
    if (draft) return;
    const last = currentId ?? stored(LAST_SESSION_KEY);
    if (last && sessions.some((s) => s.sessionId === last)) await openSession(last);
    else startDraft(stored(LAST_FOLDER_KEY));
  } catch (err) {
    set({ phase: 'error', error: errorText(err) });
  }
}

/** `/retry`: read the provider again and hand it to the core. */
export async function retry(): Promise<void> {
  // From `ready` the chat stays on screen (the composer holds the typed text).
  set(get().phase === 'ready' ? { error: null } : { phase: 'starting', error: null });
  booting = connect();
  await booting;
}

// ---- sessions ----

export async function refreshSessions(): Promise<void> {
  const { sessions } = await getClient().listSessions();
  set({ sessions: [...sessions].sort((a, b) => b.updatedAt - a.updatedAt) });
}

let drafts = 0;

export function startDraft(folder: string | null): void {
  store(LAST_SESSION_KEY, null);
  set({ currentId: null, draft: { folder, chat: newChat(DRAFT_ID), token: ++drafts } });
  if (host) void loadPluginCommands(folder ?? undefined);
}

/** `/new`: a fresh session in the folder of the current one. */
export function newSessionHere(): void {
  startDraft(currentSession()?.projectFolder ?? get().draft?.folder ?? null);
}

export async function pickFolderAndStart(): Promise<void> {
  const folder = await host!.pickFolder();
  if (folder) {
    store(LAST_FOLDER_KEY, folder);
    startDraft(folder);
  }
}

/** Incremented per sessionId on deletion so an in-flight openSession cannot re-add it. */
const deletedVersions = new Map<string, number>();

/**
 * The session's `updatedAt` as of what its chat shows: when the stored one differs, something else
 * (the CLI) wrote to it. `STALE` = known to differ.
 */
const synced = new Map<string, number>();
const STALE = -1;
/** Sessions whose chat is only the "could not open" placeholder. */
const failedLoads = new Set<string>();

function storedVersion(sessionId: string): number | undefined {
  return get().sessions.find((x) => x.sessionId === sessionId)?.updatedAt;
}

/** A turn or compaction of ours ended: what it wrote is on screen already. */
async function markSynced(sessionId: string): Promise<void> {
  try {
    await refreshSessions();
  } catch {
    return;
  }
  const version = storedVersion(sessionId);
  if (version !== undefined && synced.get(sessionId) !== STALE) synced.set(sessionId, version);
}

/** Before we write to a session: remember that others did, or `markSynced` would hide it. */
async function noteOutsideWrites(sessionId: string): Promise<void> {
  await refreshSessions().catch(() => undefined);
  if (synced.has(sessionId) && synced.get(sessionId) !== storedVersion(sessionId)) synced.set(sessionId, STALE);
}

/** Nothing runs or waits in the chat: its blocks may be replaced by the stored ones. */
function isIdle(chat: Chat): boolean {
  return !chat.busy && !chat.pending && !chat.queued.length && !chat.goal && !sending.has(chat.sessionId);
}

/** Show a session; read it the first time, after a failed read, and when the stored one changed. */
export async function openSession(sessionId: string): Promise<void> {
  set({ currentId: sessionId, draft: null });
  store(LAST_SESSION_KEY, sessionId);
  if (host) void loadPluginCommands(get().sessions.find((x) => x.sessionId === sessionId)?.projectFolder ?? undefined);
  const cached = get().chats[sessionId];
  if (cached && !isIdle(cached)) return;
  const delVer = deletedVersions.get(sessionId) ?? 0;
  const deleted = () => (deletedVersions.get(sessionId) ?? 0) !== delVer;
  const c = getClient();
  const load = !cached || failedLoads.has(sessionId);
  try {
    if (load) await c.resumeSession(sessionId);
    await refreshSessions().catch(() => undefined);
    const version = storedVersion(sessionId);
    if (!load && (version === undefined || version === synced.get(sessionId))) return;
    const { messages } = await c.sessionMessages(sessionId);
    const now = get().chats[sessionId];
    // Something was added to the chat meanwhile: keep it, the next open reads again.
    if (deleted() || now?.blocks !== cached?.blocks || (now && !isIdle(now))) return;
    const blocks = blocksFromHistory(messages);
    const chat: Chat = now
      ? { ...now, blocks, turnStart: blocks.length, hiddenToolIds: [], destructive: null }
      : newChat(sessionId, blocks);
    set({ chats: { ...get().chats, [sessionId]: chat } });
    failedLoads.delete(sessionId);
    if (version !== undefined) synced.set(sessionId, version);
    const { agents } = await c.listAgents(sessionId).catch(() => ({ agents: [] }));
    if (deleted()) return;
    if (agents.length) useOrchestratorStore.getState().hydrate(sessionId, agents);
  } catch (err) {
    // A chat already shown stays as it is.
    if (deleted() || cached || get().chats[sessionId]) return;
    failedLoads.add(sessionId);
    set({ chats: { ...get().chats, [sessionId]: notice(newChat(sessionId), `could not open the session: ${errorText(err)}`) } });
  }
}

export async function renameSession(sessionId: string, title: string): Promise<void> {
  await getClient().renameSession(sessionId, title);
  await refreshSessions();
}

/** Asks first (deletion is for good, like the CLI's `/delete`). Returns whether it was deleted. */
export async function deleteSession(sessionId: string): Promise<boolean> {
  const s = get().sessions.find((x) => x.sessionId === sessionId);
  if (!(await host!.confirm(`Delete "${s?.title || sessionId}" and its messages for good?`))) return false;
  try {
    await getClient().deleteSession(sessionId);
  } catch (err) {
    say(originNow(), `could not delete ${s?.title || sessionId}: ${errorText(err)}`);
    return false;
  }
  deletedVersions.set(sessionId, (deletedVersions.get(sessionId) ?? 0) + 1);
  const chats = { ...get().chats };
  delete chats[sessionId];
  set({ chats });
  if (get().currentId === sessionId) startDraft(s?.projectFolder ?? null);
  await refreshSessions();
  return true;
}

/** The open chat's session, created on first use for a draft. */
async function ensureSession(): Promise<string> {
  const { currentId, draft } = get();
  if (currentId) return currentId;
  const folder = draft?.folder ?? null;
  const { sessionId, session } = await getClient().createSession(folder ? { projectFolder: folder } : undefined);
  const chat = { ...(draft?.chat ?? newChat(sessionId)), sessionId };
  synced.set(sessionId, session.updatedAt);
  set({
    currentId: sessionId,
    draft: null,
    chats: { ...get().chats, [sessionId]: chat },
    sessions: [session, ...get().sessions],
  });
  store(LAST_SESSION_KEY, sessionId);
  return sessionId;
}

// ---- turns ----

/** The system prompt the CLI would send in this folder (AGENTS.md / CLAUDE.md, plugin skills). */
async function contextPrompt(folder: string | null): Promise<string | undefined> {
  if (!folder) return undefined;
  try {
    const r = await host!.cli(['context', '--prompt'], folder);
    return r.ok && r.stdout.trim() ? r.stdout : undefined;
  } catch {
    return undefined;
  }
}

interface SendOptions {
  /** The session to send to; the open chat when absent. */
  to?: string;
  /** This is the first turn of `/goal <condition>`. */
  goal?: string;
  /** This is a goal continuation, carrying these queued messages. */
  step?: Queued[];
}

/** A turn is running: keep the message (or undo the goal step) for when it ends. */
function holdBack(chat: Chat, item: Queued, step: Queued[] | undefined, front: boolean): Chat {
  if (step) {
    const goal = chat.goal && { ...chat.goal, turns: chat.goal.turns - 1 };
    return { ...chat, goal, queued: [...step, ...chat.queued] };
  }
  const queued = front ? [item, ...chat.queued] : [...chat.queued, item];
  return { ...chat, goal: item.goal ? null : chat.goal, queued };
}

async function sendTurn(display: string, prompt: string, opts: SendOptions = {}): Promise<void> {
  const openId = opts.to ?? get().currentId;
  if (openId && !get().chats[openId]) return;
  let sessionId: string;
  try {
    sessionId = opts.to ?? (await ensureSession());
  } catch (err) {
    updateChat(openId ?? DRAFT_ID, (ch) => ({
      ...ch,
      busy: false,
      blocks: [
        ...ch.blocks,
        { kind: 'user', text: display },
        { kind: 'error', text: `could not create the session: ${errorText(err)}` },
      ],
    }));
    return;
  }
  const item: Queued = { text: display, prompt, ...(opts.goal ? { goal: opts.goal } : {}) };
  flush();
  if (get().chats[sessionId]?.busy) {
    updateChat(sessionId, (ch) => holdBack(ch, item, opts.step, false));
    return;
  }
  const send = { stop: false, ended: false };
  sending.set(sessionId, send);
  updateChat(sessionId, (c) => beginTurn(c, display));
  const blocks = get().chats[sessionId]?.blocks;
  const bubble = blocks?.[blocks.length - 1];
  /** The message never became a turn: take it out of the transcript. */
  const withdraw = (ch: Chat): Chat => ({
    ...ch,
    // Events seen meanwhile belong to another turn, which is still running.
    busy: !!ch.turnId && ch.turnId !== ch.lastDoneTurnId,
    status: null,
    blocks: ch.blocks.filter((b) => b !== bubble),
    // The blocks after the bubble move down, those of a turn still running among them.
    turnStart: ch.blocks.some((b) => b === bubble) ? ch.turnStart - 1 : ch.turnStart,
  });
  const unsent = opts.step ? opts.step.map((q) => q.text) : [display];
  const c = getClient();
  try {
    let stream;
    try {
      await ensureProvider();
      await noteOutsideWrites(sessionId);
      const folder = get().sessions.find((x) => x.sessionId === sessionId)?.projectFolder ?? null;
      const systemPrompt = await contextPrompt(folder);
      // Always name it: without one the core uses the model stored with the session, not the default shown.
      const model = get().model ?? get().provider?.model ?? undefined;
      if (send.stop) {
        updateChat(sessionId, (ch) => giveBack(withdraw(ch), unsent));
        // Typed after Stop: no turn will end to send it.
        sending.delete(sessionId);
        await drainQueue(sessionId);
        return;
      }
      stream = await c.sendTurn({
        sessionId,
        text: prompt,
        permissionMode: get().permissionMode,
        ...(model ? { model } : {}),
        ...(systemPrompt ? { systemPrompt } : {}),
      });
    } catch (err) {
      // The code also means "locked by another process": no event of ours would ever end that wait.
      if (err instanceof CoreRpcError && err.code === ERROR_CODES.SESSION_BUSY && err.message.includes('already has a running turn')) {
        updateChat(sessionId, (ch) =>
          send.stop ? giveBack(withdraw(ch), unsent) : holdBack(withdraw(ch), item, opts.step, true),
        );
        sending.delete(sessionId);
        // The turn that was in the way may have ended while we were asking.
        if (send.ended) await afterTurn(sessionId);
        else if (send.stop) await drainQueue(sessionId);
        return;
      }
      updateChat(sessionId, (ch) => {
        const failed = returnQueued(giveBack(withdraw(ch), unsent));
        const shown: Chat = { ...failed, blocks: [...failed.blocks, { kind: 'error', text: errorText(err) }] };
        return shown.goal ? notice({ ...shown, goal: null }, 'goal stopped by the error (/goal <condition> to resume)') : shown;
      });
      return;
    }
    const turnId = stream.turnId ?? undefined;
    updateChat(sessionId, (ch) => (ch.turnId === null ? { ...ch, turnId: turnId ?? null } : ch));
    if (send.stop) await c.cancelTurn(sessionId, turnId).catch(() => undefined);
    for await (const ev of stream) {
      // Synthetic errors from CoreClient.failCollector are not broadcast to listeners.
      if (ev.type === 'error' && ev.seq === -1) {
        synced.set(sessionId, STALE);
        onCoreEvent(ev);
      }
    }
    flush();
  } finally {
    if (sending.get(sessionId) === send) sending.delete(sessionId);
  }
  await afterTurn(sessionId);
}

/** A turn ended: the goal loop first, then whatever was typed meanwhile. */
async function afterTurn(sessionId: string): Promise<void> {
  void markSynced(sessionId);
  await continueGoal(sessionId);
  await drainQueue(sessionId);
}

async function drainQueue(sessionId: string): Promise<void> {
  const chat = get().chats[sessionId];
  if (!chat?.queued.length || chat.busy || sending.has(sessionId)) return;
  const [head] = chat.queued;
  // Messages go as one prompt, like the TUI; a `/goal` goes by itself.
  let n = 1;
  if (!head.goal) while (n < chat.queued.length && !chat.queued[n].goal) n++;
  const take = chat.queued.slice(0, n);
  updateChat(sessionId, (c) => ({
    ...c,
    queued: c.queued.slice(n),
    goal: head.goal ? { condition: head.goal, turns: 1 } : c.goal,
  }));
  await sendTurn(take.map((q) => q.text).join('\n\n'), take.map((q) => q.prompt).join('\n\n'), {
    to: sessionId,
    goal: head.goal,
  });
}

/** After a turn: the goal loop of the CLI (`goal.rs`). */
async function continueGoal(sessionId: string): Promise<void> {
  const chat = get().chats[sessionId];
  if (!chat?.goal || chat.busy) return;
  const { goal } = chat;
  const step = nextStep(goal.condition, turnReply(chat), goal.turns);
  if (step.kind === 'continue') {
    // Typed during the goal turn: goes with the next one, not after the whole goal.
    const stop = chat.queued.findIndex((q) => q.goal);
    const take = stop < 0 ? chat.queued : chat.queued.slice(0, stop);
    updateChat(sessionId, (c) => ({ ...c, goal: { ...goal, turns: goal.turns + 1 }, queued: c.queued.slice(take.length) }));
    await sendTurn(
      [...take.map((q) => q.text), `(goal, turn ${goal.turns + 1}) keep going`].join('\n\n'),
      [...take.map((q) => q.prompt), step.prompt].join('\n\n'),
      { to: sessionId, step: take },
    );
    return;
  }
  const msg =
    step.kind === 'done'
      ? `goal met after ${goal.turns} turn(s) ✓`
      : step.kind === 'blocked'
        ? `goal blocked: ${step.why || 'the agent needs you'}`
        : `goal not met after ${goal.turns} turns; stopped (/goal <condition> to go on)`;
  updateChat(sessionId, (c) => notice({ ...c, goal: null }, msg));
}

/** Take a queued message back into the composer. */
export function takeBack(index: number): void {
  const sessionId = get().currentId;
  if (!sessionId) return;
  updateChat(sessionId, (c) => {
    const item = c.queued[index];
    return item ? giveBack({ ...c, queued: c.queued.filter((_, i) => i !== index) }, [item.text]) : c;
  });
}

/** The composer collects the text handed back to it. */
export function takeReturned(): string | null {
  const text = currentChat()?.returned ?? null;
  if (text !== null) updateChat(get().currentId ?? DRAFT_ID, (c) => ({ ...c, returned: null }));
  return text;
}

export async function cancel(): Promise<void> {
  const sessionId = get().currentId;
  if (!sessionId) return;
  const send = sending.get(sessionId);
  if (send) send.stop = true;
  const chat = get().chats[sessionId];
  if (chat?.goal) updateChat(sessionId, (c) => notice({ ...c, goal: null }, 'goal cleared'));
  updateChat(sessionId, returnQueued);
  const result = await getClient()
    .cancelTurn(sessionId, chat?.turnId ?? undefined)
    .catch(() => undefined);
  // A turn the core started has no stream to report a lost core: nothing to cancel means it is over.
  if (result && !result.cancelled && !sending.has(sessionId)) {
    updateChat(sessionId, (c) =>
      c.busy && c.turnId === chat?.turnId ? { ...c, busy: false, status: null, pending: null, lastDoneTurnId: c.turnId } : c,
    );
  }
}

export async function respondPermission(decision: PermissionDecision): Promise<void> {
  const sessionId = get().currentId;
  if (!sessionId) return;
  const chatPending = get().chats[sessionId]?.pending ?? null;
  if (chatPending) {
    updateChat(sessionId, (c) => ({ ...c, pending: null }));
    try {
      await getClient().respondPermission(chatPending.requestId, decision);
    } catch (err) {
      say({ id: sessionId, draft: null }, `could not answer the permission request: ${errorText(err)}`);
    }
    return;
  }
  const workerPending = useOrchestratorStore.getState().sessions[sessionId]?.pendingPermissions?.[0] ?? null;
  if (!workerPending) return;
  useOrchestratorStore.getState().dismissPermission(sessionId, workerPending.requestId);
  try {
    await getClient().respondPermission(workerPending.requestId, decision);
  } catch (err) {
    say({ id: sessionId, draft: null }, `could not answer the permission request: ${errorText(err)}`);
  }
}

/** The composer's submit: a slash command or a message. */
export async function submit(input: string): Promise<void> {
  const text = input.trim();
  if (!text) return;
  const cmd = parseCommand(text);
  if (!cmd) {
    await sendTurn(text, text);
    return;
  }
  await runCommand(cmd.name, cmd.arg, text);
}

// ---- slash commands ----

export function setModel(model: string | null): void {
  set({ model });
}

export function setPermissionMode(mode: PermissionMode): void {
  store(PERMISSION_KEY, mode);
  set({ permissionMode: mode });
}

/** `/model <id>`: this session uses it at once; saved as the CLI's default like `pipishrimp config set model`. */
export async function chooseModel(id: string): Promise<boolean> {
  set({ model: id });
  const r = await host!.cli(['config', 'set', 'model', id]).catch(() => null);
  if (r?.ok) {
    const p = get().provider;
    if (p) set({ provider: { ...p, model: id } });
    if (savedProvider) savedProvider = { ...savedProvider, model: id };
    if (providerWithKey) providerWithKey = { ...providerWithKey, model: id };
    providerGeneration = -1;
  }
  return !!r?.ok;
}

/** The core redacts secret-looking keys (e.g. a profile named "token-x") on config.get; writing that back would break the config. */
export function hasRedaction(v: unknown): boolean {
  if (v === '[redacted]') return true;
  if (v && typeof v === 'object') return Object.values(v).some(hasRedaction);
  return false;
}

let orchestratorSaveChain: Promise<unknown> = Promise.resolve();

/** Serialized read-modify-write for `config.set('orchestrator', ...)`; refuses redacted values. */
export function updateOrchestratorConfig(fn: (current: OrchestratorConfig | null) => OrchestratorConfig): Promise<void> {
  // Serialized: the read happens inside the chain so two quick saves never merge onto a stale read.
  const run = orchestratorSaveChain.then(async () => {
    const c = getClient();
    const v = (await c.getConfig('orchestrator')).value;
    if (hasRedaction(v)) {
      throw new Error('The orchestrator config contains a redacted value (a worker profile name that looks like a secret, e.g. one containing "token" or "key"). Rename that profile in the CLI, then retry.');
    }
    const current = v && typeof v === 'object' ? (v as OrchestratorConfig) : null;
    const next = fn(current);
    await c.setConfig('orchestrator', next);
    useOrchestratorStore.getState().setOrchestratorConfig(next);
  });
  orchestratorSaveChain = run.catch(() => undefined);
  return run;
}

export async function setOrchestrator(enabled: boolean): Promise<void> {
  return updateOrchestratorConfig((current) => ({ ...(current ?? { enabled: false }), enabled }));
}

export function usageText(chat: Chat, prices: PriceTable, fallbackModel: string | null): string {
  const u = chat.usage;
  const model = u.model ?? fallbackModel;
  const cost = estimateCost(priceOf(prices, model), u);
  const share = u.input ? Math.round((Math.min(u.cached, u.input) / u.input) * 100) : 0;
  return [
    `model   ${model ?? '(default)'}`,
    `input   ${formatTokens(u.input)} tokens (${share}% cached)`,
    `output  ${formatTokens(u.output)} tokens`,
    `cost    ${cost === null ? 'unknown (no price for this model)' : `~${formatUsd(cost)}`}`,
  ].join('\n');
}

async function cliNotice(to: Origin, args: string[], cwd?: string): Promise<void> {
  const r = await host!.cli(args, cwd).catch((err: unknown) => ({ ok: false, stdout: '', stderr: errorText(err) }));
  say(to, (r.ok ? r.stdout : r.stderr || r.stdout).trim() || '(nothing)');
}

/**
 * Send a command's prompt to the chat it was typed in. A draft that is no longer open has no
 * address: nothing is sent and the text goes back to the composer.
 */
async function sendFrom(from: Origin, typed: string, prompt: string): Promise<void> {
  if (from.id !== DRAFT_ID) return sendTurn(typed, prompt, { to: from.id });
  const here = originNow();
  if (here.id === DRAFT_ID && here.draft === from.draft) return sendTurn(typed, prompt);
  say(here, `${typed} was not sent: the chat it was typed in was closed or has moved on`);
  updateChat(here.id, (c) => giveBack(c, [typed]));
}

/**
 * An unknown command. When an uninstalled plugin provides it (the CLI names it), offer it the way
 * the TUI does: ask, then the CLI's summary of what the plugin provides and a second yes, then
 * install and run the command. Nothing is fetched before the first yes.
 */
async function offerPlugin(name: string, typed: string, folder: string | undefined, stdout: string, from: Origin): Promise<void> {
  const miss = stdout.trim() ? (JSON.parse(stdout) as { hint?: string; plugin?: string }) : {};
  if (!miss.plugin) return say(from, miss.hint ? `unknown command /${name}. ${miss.hint}` : `unknown command /${name} (try /help)`);
  const plugin = miss.plugin;
  if (!(await host!.confirm(`/${name} comes from the "${plugin}" plugin, which is not installed. Install it?`))) {
    return say(from, `unknown command /${name}. ${miss.hint ?? ''}`.trim());
  }
  say(from, `fetching the "${plugin}" plugin…`);
  const done = await host!.installPlugin(plugin);
  say(from, done.message);
  if (!done.installed) return;
  void loadPluginCommands();
  const again = await host!.cli(['plugin', 'expand', typed], folder);
  if (!again.ok) return say(from, `the "${plugin}" plugin does not provide /${name}`);
  return sendFrom(from, typed, (JSON.parse(again.stdout) as { prompt: string }).prompt);
}

export async function runCommand(name: string, arg: string, typed: string): Promise<void> {
  const s = get();
  const chat = currentChat(s);
  const session = currentSession(s);
  // Where the command was typed: the user may open another chat while it waits.
  const from = originNow();
  try {
    switch (name) {
      case 'help':
        return say(from, helpText(pluginCommandDefs(s.pluginCommands)));
      case 'new':
        return newSessionHere();
      case 'resume': {
        const hit = s.sessions.find((x) => x.sessionId === arg) ?? s.sessions.find((x) => arg && x.sessionId.startsWith(arg));
        return hit ? openSession(hit.sessionId) : say(from, `no session ${arg || '(give an id)'}`);
      }
      case 'rename':
        if (!session) return say(from, 'nothing to rename yet: send a message first');
        if (!arg) return say(from, 'usage: /rename <title>');
        await renameSession(session.sessionId, arg);
        return say(from, `renamed to ${arg}`);
      case 'model':
        if (!arg) return say(from, `model: ${s.model ?? s.provider?.model ?? '(default)'}  (switch with /model <id>, or pick one in Settings)`);
        return say(from, (await chooseModel(arg)) ? `model set to ${arg} (saved as your default)` : `model set to ${arg} for this session`);
      case 'goal': {
        if (!arg) return say(from, chat?.goal ? `goal: ${chat.goal.condition} (turn ${chat.goal.turns})` : 'no goal (/goal <condition> sets one)');
        if (['clear', 'off', 'stop', 'cancel'].includes(arg)) {
          if (chat) updateChat(chat.sessionId, (c) => ({ ...c, goal: null }));
          return say(from, 'goal cleared');
        }
        if (chat?.busy) {
          const item = { text: typed, prompt: firstPrompt(arg), goal: arg };
          return updateChat(chat.sessionId, (c) => ({ ...c, queued: [...c.queued, item] }));
        }
        if (s.currentId && !s.chats[s.currentId]) return;
        const sessionId = await ensureSession();
        updateChat(sessionId, (c) => ({ ...c, goal: { condition: arg, turns: 1 } }));
        return sendTurn(typed, firstPrompt(arg), { to: sessionId, goal: arg });
      }
      case 'compact': {
        if (!session) return say(from, 'nothing to compact yet');
        await ensureProvider();
        // A message or goal step sent during the compaction was refused and held back.
        const id = session.sessionId;
        await noteOutsideWrites(id);
        const { model, provider } = get();
        const r = await getClient()
          .compact(id, arg || undefined, model ?? provider?.model ?? undefined)
          .finally(() => setTimeout(() => void (sending.has(id) || afterTurn(id)), 0));
        return say(
          from,
          r.compacted
            ? `context compacted: ~${r.beforeTokens} -> ~${r.afterTokens} tokens (${r.summarizedMessages} messages summarised)`
            : `nothing compacted: ${r.reason ?? 'not enough history yet'}`,
        );
      }
      case 'usage':
        return say(from, chat ? usageText(chat, s.prices, s.model ?? s.provider?.model ?? null) : 'no session');
      case 'context':
        if (!session?.projectFolder && !s.draft?.folder) return say(from, 'this chat has no folder, so no context files are loaded');
        return cliNotice(from, ['context'], session?.projectFolder ?? s.draft?.folder ?? undefined);
      case 'plugins':
        void loadPluginCommands();
        return cliNotice(from, ['plugin', 'list']);
      case 'orchestrate': {
        const cfg = useOrchestratorStore.getState().orchestratorConfig;
        if (arg === 'status') {
          return say(
            from,
            `orchestrator ${cfg?.enabled ? 'on' : 'off'}; main: ${cfg?.orchestratorModel ?? '(session model)'}; workers: ${cfg?.defaultWorkerModel ?? '(inherit)'}`,
          );
        }
        if (['off', 'false', 'disable'].includes(arg)) {
          await setOrchestrator(false);
          return say(from, 'orchestrator mode off');
        }
        if (!['', 'on', 'true', 'enable'].includes(arg)) {
          return say(
            from,
            ['main', 'worker', 'profile'].includes(arg.split(' ')[0])
              ? 'set the orchestrator models and worker profiles in the Agents panel'
              : 'usage: /orchestrate [on|off|status]',
          );
        }
        await setOrchestrator(true);
        set({ agentsOpen: true });
        return say(from, 'orchestrator mode on: the main agent can delegate to worker agents (models in the Agents panel)');
      }
      case 'agents':
        return set({ agentsOpen: !s.agentsOpen });
      case 'provider':
        return say(from, 'the provider and API key belong to the CLI: run `pipishrimp login` in a terminal, then /retry');
      case 'retry':
        return retry();
      default: {
        // A plugin command: the CLI expands it exactly like the TUI does (in this chat's folder).
        const folder = session?.projectFolder ?? s.draft?.folder ?? undefined;
        const r = await host!.cli(['plugin', 'expand', typed], folder);
        if (!r.ok) return offerPlugin(name, typed, folder, r.stdout, from);
        const x = JSON.parse(r.stdout) as { prompt: string; notice: string };
        return sendFrom(from, typed, x.prompt);
      }
    }
  } catch (err) {
    say(from, `/${name} failed: ${errorText(err)}`);
  }
}
