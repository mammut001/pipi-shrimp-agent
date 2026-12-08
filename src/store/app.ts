/**
 * The whole app state and its actions. The desktop is a display of the CLI core: sessions,
 * transcripts, the provider and the orchestrator config all come from `pipishrimp serve`; the
 * slash commands behave like the CLI's.
 */
import { create } from 'zustand';

import { CoreClient } from '@/core/CoreClient';
import { getHost, type Host } from '@/core/host';
import type {
  CoreEvent,
  OrchestratorConfig,
  PermissionDecision,
  PermissionMode,
  ProviderConfig,
  SessionSummary,
} from '@/core/protocol';
import { helpText, parseCommand, pluginCommandDefs, type PluginCommand } from '@/lib/commands';
import { formatTokens, formatUsd } from '@/lib/format';
import { firstPrompt, nextStep } from '@/lib/goal';
import { buildPriceTable, estimateCost, priceOf, type PriceTable } from '@/lib/pricing';
import { applyEvent, beginTurn, blocksFromHistory, newChat, notice, turnReply, type Chat } from '@/lib/transcript';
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

const say = (text: string) => updateChat(get().currentId ?? DRAFT_ID, (c) => notice(c, text));

// Text deltas arrive per token: apply them in batches, once per frame.
let queue: CoreEvent[] = [];
let flushScheduled = false;
function flush(): void {
  flushScheduled = false;
  const events = queue;
  queue = [];
  const chats = { ...get().chats };
  let changed = false;
  for (const e of events) {
    useOrchestratorStore.getState().applyEvent(e);
    const chat = chats[e.sessionId];
    if (!chat) continue;
    const next = applyEvent(chat, e);
    if (next !== chat) {
      chats[e.sessionId] = next;
      changed = true;
    }
  }
  if (changed) set({ chats });
}
function onCoreEvent(e: CoreEvent): void {
  queue.push(e);
  if (flushScheduled) return;
  flushScheduled = true;
  if (typeof requestAnimationFrame === 'function') requestAnimationFrame(flush);
  else setTimeout(flush, 0);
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
  set({ provider: { id: p.id, style: p.style, model: p.model ?? null, baseUrl: p.baseUrl ?? null } });
}

/** The core keeps the provider in memory: hand it over again after a (re)start. */
async function ensureProvider(): Promise<void> {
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
    host = injected?.host ?? (await getHost());
    if (!client) {
      client = new CoreClient(host.transport, { client: 'desktop' });
      client.onEvent(onCoreEvent);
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
    const last = stored(LAST_SESSION_KEY);
    if (last && get().sessions.some((s) => s.sessionId === last)) await openSession(last);
    else startDraft(stored(LAST_FOLDER_KEY));
  } catch (err) {
    set({ phase: 'error', error: errorText(err) });
  }
}

/** `/retry`: read the provider again and hand it to the core. */
export async function retry(): Promise<void> {
  set({ phase: 'starting', error: null });
  booting = connect();
  await booting;
}

// ---- sessions ----

export async function refreshSessions(): Promise<void> {
  const { sessions } = await getClient().listSessions();
  set({ sessions: [...sessions].sort((a, b) => b.updatedAt - a.updatedAt) });
}

export function startDraft(folder: string | null): void {
  store(LAST_SESSION_KEY, null);
  set({ currentId: null, draft: { folder, chat: newChat(DRAFT_ID) } });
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

export async function openSession(sessionId: string): Promise<void> {
  set({ currentId: sessionId, draft: null });
  store(LAST_SESSION_KEY, sessionId);
  if (host) void loadPluginCommands(get().sessions.find((x) => x.sessionId === sessionId)?.projectFolder ?? undefined);
  if (get().chats[sessionId]) return;
  const c = getClient();
  try {
    await c.resumeSession(sessionId);
    const { messages } = await c.sessionMessages(sessionId);
    set({ chats: { ...get().chats, [sessionId]: newChat(sessionId, blocksFromHistory(messages)) } });
    const { agents } = await c.listAgents(sessionId).catch(() => ({ agents: [] }));
    if (agents.length) useOrchestratorStore.getState().hydrate(sessionId, agents);
  } catch (err) {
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
    say(`could not delete ${s?.title || sessionId}: ${errorText(err)}`);
    return false;
  }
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

async function sendTurn(display: string, prompt: string): Promise<void> {
  const sessionId = await ensureSession();
  const chat = get().chats[sessionId];
  if (chat?.busy) {
    say('a turn is in progress (Stop to cancel)');
    return;
  }
  updateChat(sessionId, (c) => beginTurn(c, display));
  const c = getClient();
  try {
    await ensureProvider();
    const folder = get().sessions.find((x) => x.sessionId === sessionId)?.projectFolder ?? null;
    const systemPrompt = await contextPrompt(folder);
    const model = get().model ?? undefined;
    const stream = await c.sendTurn({
      sessionId,
      text: prompt,
      permissionMode: get().permissionMode,
      ...(model ? { model } : {}),
      ...(systemPrompt ? { systemPrompt } : {}),
    });
    for await (const _ of stream) {
      // events reach the transcript through onCoreEvent; this only waits for the end
    }
  } catch (err) {
    updateChat(sessionId, (ch) => ({ ...ch, busy: false, blocks: [...ch.blocks, { kind: 'error', text: errorText(err) }] }));
  }
  flush();
  void refreshSessions().catch(() => undefined);
  await continueGoal(sessionId);
}

/** After a turn: the goal loop of the CLI (`goal.rs`). */
async function continueGoal(sessionId: string): Promise<void> {
  const chat = get().chats[sessionId];
  if (!chat?.goal || chat.busy) return;
  const { goal } = chat;
  const step = nextStep(goal.condition, turnReply(chat), goal.turns);
  if (step.kind === 'continue') {
    updateChat(sessionId, (c) => ({ ...c, goal: { ...goal, turns: goal.turns + 1 } }));
    await sendTurn(`(goal, turn ${goal.turns + 1}) keep going`, step.prompt);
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

export async function cancel(): Promise<void> {
  const sessionId = get().currentId;
  if (!sessionId) return;
  const chat = get().chats[sessionId];
  if (chat?.goal) updateChat(sessionId, (c) => notice({ ...c, goal: null }, 'goal cleared'));
  await getClient()
    .cancelTurn(sessionId, chat?.turnId ?? undefined)
    .catch(() => undefined);
}

export async function respondPermission(decision: PermissionDecision): Promise<void> {
  const sessionId = get().currentId;
  const pending = sessionId ? get().chats[sessionId]?.pending : null;
  if (!sessionId || !pending) return;
  updateChat(sessionId, (c) => ({ ...c, pending: null }));
  try {
    await getClient().respondPermission(pending.requestId, decision);
  } catch (err) {
    say(`could not answer the permission request: ${errorText(err)}`);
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
    if (providerWithKey) providerWithKey = { ...providerWithKey, model: id };
    providerGeneration = -1;
  }
  return !!r?.ok;
}

export async function setOrchestrator(enabled: boolean): Promise<void> {
  const c = getClient();
  const v = (await c.getConfig('orchestrator')).value;
  const next: OrchestratorConfig = { ...((v && typeof v === 'object' ? v : {}) as OrchestratorConfig), enabled };
  await c.setConfig('orchestrator', next);
  useOrchestratorStore.getState().setOrchestratorConfig(next);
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

async function cliNotice(args: string[], cwd?: string): Promise<void> {
  const r = await host!.cli(args, cwd).catch((err: unknown) => ({ ok: false, stdout: '', stderr: errorText(err) }));
  say((r.ok ? r.stdout : r.stderr || r.stdout).trim() || '(nothing)');
}

/**
 * An unknown command. When an uninstalled plugin provides it (the CLI names it), offer it the way
 * the TUI does: ask, then the CLI's summary of what the plugin provides and a second yes, then
 * install and run the command. Nothing is fetched before the first yes.
 */
async function offerPlugin(name: string, typed: string, folder: string | undefined, stdout: string): Promise<void> {
  const miss = stdout.trim() ? (JSON.parse(stdout) as { hint?: string; plugin?: string }) : {};
  if (!miss.plugin) return say(miss.hint ? `unknown command /${name}. ${miss.hint}` : `unknown command /${name} (try /help)`);
  const plugin = miss.plugin;
  if (!(await host!.confirm(`/${name} comes from the "${plugin}" plugin, which is not installed. Install it?`))) {
    return say(`unknown command /${name}. ${miss.hint ?? ''}`.trim());
  }
  say(`fetching the "${plugin}" plugin…`);
  const done = await host!.installPlugin(plugin);
  say(done.message);
  if (!done.installed) return;
  void loadPluginCommands();
  const again = await host!.cli(['plugin', 'expand', typed], folder);
  if (!again.ok) return say(`the "${plugin}" plugin does not provide /${name}`);
  return sendTurn(typed, (JSON.parse(again.stdout) as { prompt: string }).prompt);
}

export async function runCommand(name: string, arg: string, typed: string): Promise<void> {
  const s = get();
  const chat = currentChat(s);
  const session = currentSession(s);
  try {
    switch (name) {
      case 'help':
        return say(helpText(pluginCommandDefs(s.pluginCommands)));
      case 'new':
        return newSessionHere();
      case 'resume': {
        const hit = s.sessions.find((x) => x.sessionId === arg) ?? s.sessions.find((x) => arg && x.sessionId.startsWith(arg));
        return hit ? openSession(hit.sessionId) : say(`no session ${arg || '(give an id)'}`);
      }
      case 'rename':
        if (!session) return say('nothing to rename yet: send a message first');
        if (!arg) return say('usage: /rename <title>');
        await renameSession(session.sessionId, arg);
        return say(`renamed to ${arg}`);
      case 'model':
        if (!arg) return say(`model: ${s.model ?? s.provider?.model ?? '(default)'}  (switch with /model <id>, or pick one in Settings)`);
        return say((await chooseModel(arg)) ? `model set to ${arg} (saved as your default)` : `model set to ${arg} for this session`);
      case 'goal': {
        if (!arg) return say(chat?.goal ? `goal: ${chat.goal.condition} (turn ${chat.goal.turns})` : 'no goal (/goal <condition> sets one)');
        if (arg === 'clear') {
          if (chat) updateChat(chat.sessionId, (c) => ({ ...c, goal: null }));
          return say('goal cleared');
        }
        if (chat?.busy) return say('a turn is in progress (Stop to cancel)');
        const sessionId = await ensureSession();
        updateChat(sessionId, (c) => ({ ...c, goal: { condition: arg, turns: 1 } }));
        return sendTurn(typed, firstPrompt(arg));
      }
      case 'compact': {
        if (!session) return say('nothing to compact yet');
        const r = await getClient().compact(session.sessionId, arg || undefined);
        return say(
          r.compacted
            ? `context compacted: ~${r.beforeTokens} -> ~${r.afterTokens} tokens (${r.summarizedMessages} messages summarised)`
            : `nothing compacted: ${r.reason ?? 'not enough history yet'}`,
        );
      }
      case 'usage':
        return say(chat ? usageText(chat, s.prices, s.model ?? s.provider?.model ?? null) : 'no session');
      case 'context':
        if (!session?.projectFolder && !s.draft?.folder) return say('this chat has no folder, so no context files are loaded');
        return cliNotice(['context'], session?.projectFolder ?? s.draft?.folder ?? undefined);
      case 'plugins':
        void loadPluginCommands();
        return cliNotice(['plugin', 'list']);
      case 'orchestrate': {
        const cfg = useOrchestratorStore.getState().orchestratorConfig;
        if (arg === 'status') {
          return say(
            `orchestrator ${cfg?.enabled ? 'on' : 'off'}; main: ${cfg?.orchestratorModel ?? '(session model)'}; workers: ${cfg?.defaultWorkerModel ?? '(inherit)'}`,
          );
        }
        if (arg === 'off') {
          await setOrchestrator(false);
          return say('orchestrator mode off');
        }
        await setOrchestrator(true);
        set({ agentsOpen: true });
        return say('orchestrator mode on: the main agent can delegate to worker agents (models in the Agents panel)');
      }
      case 'agents':
        return set({ agentsOpen: !s.agentsOpen });
      case 'provider':
        return say('the provider and API key belong to the CLI: run `pipishrimp login` in a terminal, then /retry');
      case 'retry':
        return retry();
      default: {
        // A plugin command: the CLI expands it exactly like the TUI does (in this chat's folder).
        const folder = session?.projectFolder ?? s.draft?.folder ?? undefined;
        const r = await host!.cli(['plugin', 'expand', typed], folder);
        if (!r.ok) return offerPlugin(name, typed, folder, r.stdout);
        const x = JSON.parse(r.stdout) as { prompt: string; notice: string };
        return sendTurn(typed, x.prompt);
      }
    }
  } catch (err) {
    say(`/${name} failed: ${errorText(err)}`);
  }
}
