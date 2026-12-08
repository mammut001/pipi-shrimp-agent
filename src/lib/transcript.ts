/**
 * The chat transcript, built the way the CLI's TUI builds it (`tui/state.rs`): a list of blocks
 * fed by core events, plus the bits of turn state the UI shows. Pure functions only.
 */
import type { AgentStatus, CoreEvent, HistoryMessage, RiskLevel, ToolCallInfo, ToolImage } from '@/core/protocol';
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
  model: string | null;
}

export interface Goal {
  condition: string;
  /** Turns sent for this goal so far. */
  turns: number;
}

export interface Chat {
  sessionId: string;
  blocks: Block[];
  busy: boolean;
  turnId: string | null;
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

export const emptyUsage = (): Usage => ({ input: 0, output: 0, cached: 0, model: null });

export function newChat(sessionId: string, blocks: Block[] = []): Chat {
  return {
    sessionId,
    blocks,
    busy: false,
    turnId: null,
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

/** The user sent `display`: the turn starts. */
export function beginTurn(chat: Chat, display: string): Chat {
  const blocks: Block[] = [...chat.blocks, { kind: 'user', text: display }];
  return { ...chat, blocks, busy: true, status: null, pending: null, turnStart: blocks.length };
}

/** Apply one core event of this chat's session (events of other sessions are ignored). */
export function applyEvent(chat: Chat, e: CoreEvent): Chat {
  if (e.sessionId !== chat.sessionId) return chat;
  const c = e.turnId ? { ...chat, turnId: e.turnId } : chat;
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
    case 'tools_cancelled':
      return notice(c, `tools cancelled: ${e.tools.map((t) => t.name).join(', ')}`);
    case 'status_update':
      if (e.message.startsWith(DESTRUCTIVE)) return { ...c, destructive: e.message.slice(DESTRUCTIVE.length).trim() };
      // A plugin server that could not start (once per server per session): kept in the
      // transcript, as headless `run` always prints it, or "no browser tools" has no reason.
      if (e.message.startsWith(PLUGIN_NOTICE)) return { ...notice(c, e.message), status: e.message };
      if (e.message === FINISH_CHECK) return { ...notice(c, e.message), status: e.message };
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
      const u = e.tokenUsage;
      const usage = u
        ? {
            input: c.usage.input + u.inputTokens,
            output: c.usage.output + u.outputTokens,
            cached: c.usage.cached + (u.cacheReadTokens ?? 0),
            model: u.model ?? c.usage.model,
          }
        : c.usage;
      return { ...c, busy: false, pending: null, status: null, usage };
    }
    case 'error': {
      const stopped: Chat = { ...c, busy: false, pending: null, status: null, blocks: [...c.blocks, { kind: 'error', text: e.error }] };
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
