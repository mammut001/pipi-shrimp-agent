import type { WorkflowAgent } from '@/types/workflow';
import { truncate, type WorkflowInboxPromptItem } from './workflowPromptBuilder';

const WORKFLOW_NOTIFICATION_VERSION = 1;

/** Tiny in-memory inbox that carries agent_output notes between workflow agents of one run. */
interface InboxMessage {
  id: string;
  teamId: string;
  fromAgentId: string;
  toAgentId: string;
  content: string;
  createdAt: number;
  read: boolean;
}

const inbox = new Map<string, InboxMessage>();
let inboxSeq = 0;

function sendMessage(msg: Omit<InboxMessage, 'id' | 'createdAt' | 'read'> & { messageType?: string }): void {
  const id = `wfmsg-${++inboxSeq}`;
  inbox.set(id, {
    id,
    teamId: msg.teamId,
    fromAgentId: msg.fromAgentId,
    toAgentId: msg.toAgentId,
    content: msg.content,
    createdAt: Date.now(),
    read: false,
  });
}

function listUnread(agentId: string): InboxMessage[] {
  return [...inbox.values()].filter((m) => m.toAgentId === agentId && !m.read);
}

function markRead(id: string): void {
  const m = inbox.get(id);
  if (m) m.read = true;
}

interface WorkflowNotificationContent {
  version: number;
  kind: 'agent_output';
  runId: string;
  summary: string;
  fullLength: number;
  full?: string;
  timestamp: number;
}

function serializeNotification(content: WorkflowNotificationContent): string {
  return JSON.stringify(content);
}

function parseNotification(raw: string): WorkflowNotificationContent | null {
  try {
    const parsed = JSON.parse(raw) as WorkflowNotificationContent;
    if (parsed?.kind !== 'agent_output' || !parsed.runId) {
      return null;
    }
    return parsed;
  } catch {
    return null;
  }
}

export async function notifyOnComplete(
  fromAgent: WorkflowAgent,
  agents: WorkflowAgent[],
  output: string,
  runId: string,
): Promise<void> {
  const targetAgents = (fromAgent.notifyOnComplete ?? [])
    .map((id) => agents.find((agent) => agent.id === id))
    .filter((agent): agent is WorkflowAgent => Boolean(agent));

  const summary = output.slice(0, 600);
  const fullOutputIds = new Set(
    (fromAgent.notifyFullOutputAgentIds ?? []).filter((id) => fromAgent.notifyOnComplete?.includes(id)),
  );

  for (const target of targetAgents) {
    sendMessage({
      teamId: runId,
      fromAgentId: fromAgent.id,
      toAgentId: target.id,
      messageType: 'status_update',
      content: serializeNotification({
        version: WORKFLOW_NOTIFICATION_VERSION,
        kind: 'agent_output',
        runId,
        summary,
        fullLength: output.length,
        ...(fullOutputIds.has(target.id) ? { full: truncate(output) } : {}),
        timestamp: Date.now(),
      }),
    });
  }
}

export function readAgentInbox(
  agentId: string,
  runId: string,
  agents: WorkflowAgent[],
): WorkflowInboxPromptItem[] {
  const unreadMessages = listUnread(agentId)
    .filter((message) => message.teamId === runId)
    .sort((left, right) => left.createdAt - right.createdAt);

  const promptItems: WorkflowInboxPromptItem[] = [];

  for (const message of unreadMessages) {
    const payload = parseNotification(message.content);
    if (!payload || payload.runId !== runId) {
      continue;
    }

    const fromAgentName = agents.find((agent) => agent.id === message.fromAgentId)?.name ?? message.fromAgentId;
    promptItems.push({
      fromAgentId: message.fromAgentId,
      fromAgentName,
      summary: payload.summary,
      fullLength: payload.fullLength,
      ...(payload.full !== undefined ? { full: payload.full } : {}),
      createdAt: payload.timestamp || message.createdAt,
    });
    markRead(message.id);
  }

  return promptItems;
}

/** Test helpers for the in-memory inbox. */
export function clearWorkflowInbox(): void {
  inbox.clear();
}

export function getUnreadWorkflowMessages(agentId: string): unknown[] {
  return listUnread(agentId);
}
