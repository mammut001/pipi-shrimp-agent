/**
 * The chat transcript, built the way the CLI's TUI builds it (`tui/state.rs`): a list of blocks
 * fed by core events, plus the bits of turn state the UI shows. Pure functions only.
 */
import { isTerminalEvent } from '@/core/protocol';
import type { AgentStatus, CoreEvent, HistoryMessage, RiskLevel, TokenUsageWire, ToolCallInfo, ToolImage } from '@/core/protocol';
import { roleLabel } from './format';

export type Block =
  | { kind: 'user'; text: string }
  | { kind: 'assistant'; text: string }
  | { kind: 'reasoning'; text: string }
  | {
      kind: 'tool';
      id: string;
      name: string;
      args: string;
      result: string | null;
      isError: boolean;
      /** Screenshots the tool returned; the model saw them too (if it reads images). */
      images: ToolImage[];
    }
  | { kind: 'notice'; text: string }
  | { kind: 'error'; text: string }
  | { kind: 'agent'; status: AgentStatus | null; text: string };

export interface PendingPermission {
  requestId: string;
  tool: ToolCallInfo;
  risk: RiskLevel;
  /** Set when the core flagged the call as destructive: then there is no "allow for the session". */
  destructive: string | null;
  /** What "allow for the session" grants: the tool, or a plugin server's tools (`browser__playwright__*`). */
  scope: string | null;
}

export interface Usage {
  input: number;
  output: number;
  cached: number;
  /** Part of `input` written to the prompt cache, and the one-hour part of that. */
  cacheWrite: number;
  cacheWrite1h: number;
  model: string | null;
}

export interface Goal {
  condition: string;
  /** Turns sent for this goal so far. */
  turns: number;
}

/** A message typed while a turn ran, waiting for its end. */
export interface Queued {
  /** What was typed: shown, and handed back to the composer. */
  text: string;
  /** What the model gets (differs for an expanded command). */
  prompt: string;
  /** Set for `/goal <condition>`. */
  goal?: string;
}

export interface Chat {
  sessionId: string;
  blocks: Block[];
  busy: boolean;
  turnId: string | null;
  /** The last turn that ended: an event of any other turn means one is running. */
  lastDoneTurnId: string | null;
  queued: Queued[];
  /** Unsent text on its way back to the composer. */
  returned: string | null;
  /** Latest `status_update` of the running turn. */
  status: string | null;
  pending: PendingPermission | null;
  usage: Usage;
  goal: Goal | null;
  /** `spawn_agent` calls: the agent notices cover them. */
  hiddenToolIds: string[];
  destructive: string | null;
  /** Index of the first block of the running (or last) turn: the goal verdict is read from there. */
  turnStart: number;
}

export const emptyUsage = (): Usage => ({ input: 0, output: 0, cached: 0, cacheWrite: 0, cacheWrite1h: 0, model: null });

function addUsage(usage: Usage, u: TokenUsageWire | null | undefined): Usage {
  if (!u) return usage;
  return {
    input: usage.input + u.inputTokens,
    output: usage.output + u.outputTokens,
    cached: usage.cached + (u.cacheReadTokens ?? 0),
    cacheWrite: usage.cacheWrite + (u.cacheWriteTokens ?? 0),
    cacheWrite1h: usage.cacheWrite1h + (u.cacheWrite1hTokens ?? 0),
    model: u.model ?? usage.model,
  };
}

export function newChat(sessionId: string, blocks: Block[] = []): Chat {
  return {
    sessionId,
    blocks,
    busy: false,
    turnId: null,
    lastDoneTurnId: null,
    queued: [],
    returned: null,
    status: null,
    pending: null,
    usage: emptyUsage(),
    goal: null,
    hiddenToolIds: [],
    destructive: null,
    turnStart: blocks.length,
  };
}

const DESTRUCTIVE = '⚠ destructive:';
/** `pipishrimp_plugins::NOTICE_PREFIX`: a plugin process failed. */
const PLUGIN_NOTICE = 'plugin: ';
/** Core `FINISH_CHECK_STATUS`: the model takes one more step, so a new answer follows. */
const FINISH_CHECK = 'checking the answer: one more step';

function appendText(blocks: Block[], kind: 'assistant' | 'reasoning', text: string): Block[] {
  const last = blocks[blocks.length - 1];
  if (last && last.kind === kind) return [...blocks.slice(0, -1), { kind, text: last.text + text }];
  return [...blocks, { kind, text }];
}

export function notice(chat: Chat, text: string): Chat {
  return { ...chat, blocks: [...chat.blocks, { kind: 'notice', text }] };
}

/** Core `MODEL_RETRY_PREFIX`: the reply so far is dropped and streamed again. */
const MODEL_RETRY = 'asking the model again (the text above is replaced): ';

export function giveBack(chat: Chat, texts: string[]): Chat {
  if (!texts.length) return chat;
  return { ...chat, returned: [...(chat.returned ? [chat.returned] : []), ...texts].join('\n\n') };
}

/** The turn was stopped or failed: queued messages go back to the composer instead of being sent. */
export function returnQueued(chat: Chat): Chat {
  return chat.queued.length ? { ...giveBack(chat, chat.queued.map((q) => q.text)), queued: [] } : chat;
}

/** Give a result to the tool blocks from `from` on that have none and match. */
function closeTools(blocks: Block[], from: number, result: string, match: (id: string) => boolean = () => true): Block[] {
  return blocks.map((b, i) =>
    i >= from && b.kind === 'tool' && b.result === null && match(b.id) ? { ...b, result, isError: true } : b,
  );
}

/** The user sent `display`: the turn starts. */
export function beginTurn(chat: Chat, display: string): Chat {
  const blocks: Block[] = [...chat.blocks, { kind: 'user', text: display }];
  return { ...chat, blocks, busy: true, turnId: null, status: null, pending: null, turnStart: blocks.length };
}

/** Apply one core event of this chat's session (events of other sessions are ignored). */
export function applyEvent(chat: Chat, e: CoreEvent): Chat {
  if (e.sessionId !== chat.sessionId) return chat;
  // A turn the core started itself (orchestrator continuation) announces itself only by its events.
  const started = !chat.busy && !!e.turnId && e.turnId !== chat.lastDoneTurnId && !isTerminalEvent(e);
  const base = started ? { ...chat, busy: true, status: null, turnStart: chat.blocks.length } : chat;
  const c = e.turnId ? { ...base, turnId: e.turnId } : base;
  switch (e.type) {
    case 'text_delta':
      return { ...c, blocks: appendText(c.blocks, 'assistant', e.content) };
    case 'reasoning_delta':
      return { ...c, blocks: appendText(c.blocks, 'reasoning', e.content) };
    case 'tool_call':
      if (e.tool.name === 'spawn_agent') return { ...c, hiddenToolIds: [...c.hiddenToolIds, e.tool.id] };
      return {
        ...c,
        blocks: [
          ...c.blocks,
          { kind: 'tool', id: e.tool.id, name: e.tool.name, args: e.tool.arguments, result: null, isError: false, images: [] },
        ],
      };
    case 'tool_result': {
      if (c.hiddenToolIds.includes(e.id)) {
        const rest = { ...c, hiddenToolIds: c.hiddenToolIds.filter((id) => id !== e.id) };
        return e.isError ? notice(rest, `spawn_agent failed: ${e.content.split('\n')[0]}`) : rest;
      }
      let found = false;
      const blocks = [...c.blocks];
      for (let i = blocks.length - 1; i >= 0; i--) {
        const b = blocks[i];
        if (b.kind === 'tool' && b.id === e.id) {
          blocks[i] = { ...b, result: e.content, isError: e.isError, images: e.images ?? [] };
          found = true;
          break;
        }
      }
      return found ? { ...c, blocks } : notice(c, `tool result ${e.id}: ${e.content}`);
    }
    case 'tools_cancelled': {
      const ids = new Set(e.tools.map((t) => t.id));
      const closed = {
        ...c,
        blocks: closeTools(c.blocks, 0, 'Cancelled by user.', (id) => ids.has(id)),
        hiddenToolIds: c.hiddenToolIds.filter((id) => !ids.has(id)),
      };
      return notice(closed, `tools cancelled: ${e.tools.map((t) => t.name).join(', ')}`);
    }
    case 'status_update':
      if (e.message.startsWith(DESTRUCTIVE)) return { ...c, destructive: e.message.slice(DESTRUCTIVE.length).trim() };
      // A plugin server that could not start (once per server per session): kept in the
      // transcript, as headless `run` always prints it, or "no browser tools" has no reason.
      if (e.message.startsWith(PLUGIN_NOTICE)) return { ...notice(c, e.message), status: e.message };
      if (e.message === FINISH_CHECK) return { ...notice(c, e.message), status: e.message };
      if (e.message.startsWith(MODEL_RETRY)) {
        // The core dropped the calls of that attempt: no result will come.
        const blocks = closeTools(c.blocks, c.turnStart, 'Not run: the model was asked again.');
        return { ...notice({ ...c, blocks, hiddenToolIds: [] }, e.message), status: e.message };
      }
      return { ...c, status: e.message };
    case 'compaction':
      return notice(
        c,
        `context compacted: ~${e.beforeTokens} -> ~${e.afterTokens} tokens (${e.summarizedMessages} messages summarised)`,
      );
    case 'permission_request':
      return {
        ...c,
        pending: { requestId: e.requestId, tool: e.tool, risk: e.risk, destructive: c.destructive, scope: e.suggestedScope ?? null },
        destructive: null,
      };
    case 'completion_update':
      return e.detail ? { ...c, status: e.detail } : c;
    case 'turn_complete': {
      const usage = addUsage(c.usage, e.tokenUsage);
      const blocks = closeTools(c.blocks, c.turnStart, '(no result)');
      return { ...c, blocks, busy: false, pending: null, status: null, usage, lastDoneTurnId: c.turnId };
    }
    case 'error': {
      const blocks: Block[] = [...closeTools(c.blocks, c.turnStart, '(no result)'), { kind: 'error', text: e.error }];
      // A failed turn was paid for too.
      const usage = addUsage(c.usage, e.tokenUsage);
      const stopped = returnQueued({ ...c, busy: false, pending: null, status: null, blocks, usage, lastDoneTurnId: c.turnId });
      return c.goal ? notice({ ...stopped, goal: null }, 'goal stopped by the error (/goal <condition> to resume)') : stopped;
    }
    case 'agent_started': {
      const name = e.profile || roleLabel(e.role);
      return { ...c, blocks: [...c.blocks, { kind: 'agent', status: null, text: `${name} (${e.model}): ${e.task}` }] };
    }
    case 'agent_finished': {
      const secs = Math.round(e.elapsedMs / 100) / 10;
      const first = e.summary.split('\n')[0] ?? '';
      return { ...c, blocks: [...c.blocks, { kind: 'agent', status: e.status, text: `${e.status} after ${secs}s: ${first}` }] };
    }
    default:
      return c;
  }
}

/** The assistant text of the current (or last) turn: what the goal verdict is read from. */
export function turnReply(chat: Chat): string {
  return chat.blocks
    .slice(chat.turnStart)
    .filter((b): b is Extract<Block, { kind: 'assistant' }> => b.kind === 'assistant')
    .map((b) => b.text)
    .join('\n');
}

/** Stored conversation (`session.messages`) -> blocks. Tool results join their call. */
export function blocksFromHistory(messages: HistoryMessage[]): Block[] {
  const blocks: Block[] = [];
  const toolAt = new Map<string, number>();
  for (const m of messages) {
    if (m.role === 'tool') {
      const i = m.toolCallId ? toolAt.get(m.toolCallId) : undefined;
      const b = i === undefined ? undefined : blocks[i];
      if (b && b.kind === 'tool') {
        blocks[i as number] = { ...b, result: m.content, isError: !!m.isError, images: m.images ?? [] };
      }
      continue;
    }
    if (m.role === 'user') {
      if (m.content.trim()) blocks.push({ kind: 'user', text: m.content });
      continue;
    }
    if (m.content.trim()) blocks.push({ kind: 'assistant', text: m.content });
    for (const call of m.toolCalls ?? []) {
      if (call.name === 'spawn_agent') continue;
      toolAt.set(call.id, blocks.length);
      blocks.push({ kind: 'tool', id: call.id, name: call.name, args: call.arguments, result: null, isError: false, images: [] });
    }
  }
  return blocks;
}
