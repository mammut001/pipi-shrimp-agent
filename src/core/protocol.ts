/**
 * Hand-written TS mirror of the `pipishrimp-protocol` Rust crate
 * (docs/design/core-protocol.md). All wire fields are camelCase.
 * Drift is caught by __tests__/protocolGolden.test.ts.
 */

export const PROTOCOL_VERSION = 1;
/** The lowest protocol version this client still speaks. */
export const MIN_PROTOCOL_VERSION = 1;

export type ClientKind = 'tui' | 'headless' | 'desktop';
export type PermissionMode = 'ask' | 'deny' | 'allow-read-only' | 'allow-all';
export type PermissionDecision = 'allow_once' | 'allow_session' | 'deny';
export type RiskLevel = 'low' | 'medium' | 'high';
export type CompletionState = 'running' | 'stalled' | 'verifying' | 'accepted' | 'rejected';
export type ToolsCancelReason = 'user_cancel' | 'ownership_lost' | 'aborted';
export type RunState = 'accepted' | 'rejected' | 'complete' | 'error';

export const ERROR_CODES = {
  PARSE_ERROR: -32700,
  INVALID_REQUEST: -32600,
  METHOD_NOT_FOUND: -32601,
  INVALID_PARAMS: -32602,
  INTERNAL_ERROR: -32603,
  SESSION_BUSY: -32001,
  PERMISSION_DENIED: -32002,
  /** models.list: no provider / key configured. */
  PROVIDER_NOT_CONFIGURED: -32007,
} as const;

export interface RpcErrorBody {
  code: number;
  message: string;
  data?: unknown;
}

export interface SessionSummary {
  sessionId: string;
  title: string | null;
  createdAt: number;
  updatedAt: number;
  projectFolder: string | null;
  model: string | null;
}

export interface ProviderConfig {
  id: string;
  style: string;
  baseUrl?: string;
  model?: string;
  apiKey?: string;
}

export interface ToolCallInfo {
  id: string;
  name: string;
  arguments: string;
}

export interface TokenUsageWire {
  inputTokens: number;
  outputTokens: number;
  model?: string | null;
  /** Part of `inputTokens` the provider served from its prompt cache (absent when 0). */
  cacheReadTokens?: number;
  /** Part of inputTokens written to the provider's prompt cache (omitted when 0). */
  cacheWriteTokens?: number;
  /** Part of cacheWriteTokens written with the one-hour lifetime (twice the input price; omitted when 0). */
  cacheWrite1hTokens?: number;
}

// ---- Orchestrator mode (a main agent that spawns worker agents) ----

export type AgentRole = 'explore' | 'code' | 'review' | 'general';
export type AgentStatus = 'running' | 'done' | 'failed' | 'cancelled' | 'timed_out';
export type AgentActivityKind = 'text' | 'tool' | 'status';

/** A named worker (`spawn_agent profile=<name>`): fixed role plus optional model and extra instructions. */
export interface WorkerProfile {
  role: AgentRole;
  model?: string;
  prompt?: string;
  /** Run this worker as another coding agent installed here (`claude`, `agy`, `cursor-agent`) in a git worktree, any role; `model` is then that tool's model. */
  agent?: string;
}

export interface OrchestratorConfig {
  enabled: boolean;
  orchestratorModel?: string;
  workerModels?: Partial<Record<AgentRole, string>>;
  defaultWorkerModel?: string;
  maxConcurrent?: number;
  workerMaxToolRounds?: number;
  workerTimeoutSecs?: number;
  autoContinue?: boolean;
  /** Name `^[a-z][a-z0-9_-]{0,23}$`, not a role name, at most 12. */
  workerProfiles?: Record<string, WorkerProfile>;
}

/** One item of `agent.list`. Note: `sessionId` here is the WORKER's session id. */
export interface AgentSummary {
  agentId: string;
  parentSessionId: string;
  sessionId: string;
  role: AgentRole;
  model: string;
  task: string;
  /** Worker profile name, when spawned with one. */
  profile?: string;
  status: AgentStatus;
  elapsedMs: number;
  usage?: TokenUsageWire | null;
  costUsd?: number | null;
  lastActivity?: string | null;
  summary?: string | null;
}

// ---- Requests / results ----

export interface InitializeParams {
  /** The highest protocol version the client speaks. */
  protocolVersion: number;
  /** The lowest it speaks (default: protocolVersion). */
  minProtocolVersion?: number;
  client: ClientKind;
  capabilities?: string[];
}
export interface InitializeResult {
  /** The chosen version. */
  protocolVersion: number;
  /** The range the core speaks. */
  minProtocolVersion?: number;
  maxProtocolVersion?: number;
  /** Database schema version the core supports. */
  schemaVersion?: number;
  coreVersion: string;
  tools: string[];
}

export interface SessionCreateParams {
  title?: string;
  projectFolder?: string;
  model?: string;
}
export interface SessionCreateResult {
  sessionId: string;
  session: SessionSummary;
}
export interface SessionResumeParams {
  sessionId: string;
}
export interface SessionResumeResult {
  sessionId: string;
  session: SessionSummary;
  messageCount: number;
  lastSeq: number;
}

/** An image a tool returned (a browser screenshot): base64 `data` of `mimeType`. */
export interface ToolImage {
  mimeType: string;
  data: string;
}

/** One stored message of `session.messages` (oldest first; system messages are not returned). */
export interface HistoryMessage {
  role: 'user' | 'assistant' | 'tool';
  content: string;
  toolCalls?: ToolCallInfo[];
  toolCallId?: string;
  isError?: boolean;
  images?: ToolImage[];
}
export interface SessionListResult {
  sessions: SessionSummary[];
}

export interface AcceptanceCommandSpec {
  command: string;
  timeoutMs?: number;
}

/** Optional per-turn overrides shared by turn.send and run.start (core-protocol.md). */
export interface TurnOverrides {
  /** Replaces the core's default system prompt for this turn. */
  systemPrompt?: string;
  /** Appended (blank line) to the system prompt the turn uses; max 16000 chars, no NUL. Main agent only. */
  systemPromptSuffix?: string;
  /** Absent = all tools, [] = no tools. */
  allowedTools?: string[];
  maxToolRounds?: number;
  /** Attach a contract requiring a valid [[DELIVERY]] block even without commands. */
  requireDeliveryReport?: boolean;
  acceptanceCommands?: AcceptanceCommandSpec[];
  /** Provider for this turn only (agent-specific key / endpoint). */
  provider?: ProviderConfig;
  /** Context window (tokens) for this turn's automatic compaction threshold. */
  contextWindow?: number;
  /**
   * Orchestrator mode for this turn. Absent = the core's persisted `orchestrator` config decides;
   * `{ enabled: false }` forces it off.
   */
  orchestrator?: OrchestratorConfig;
}

export interface TurnSendParams extends TurnOverrides {
  sessionId: string;
  text: string;
  model?: string;
  executionMode?: string;
  permissionMode?: PermissionMode;
  acceptCommands?: string[];
  maxRepairTurns?: number;
}
export interface TurnSendResult {
  turnId: string;
}
export interface TurnCancelParams {
  sessionId: string;
  turnId?: string;
}
export interface TurnCancelResult {
  cancelled: boolean;
}

export interface PermissionRespondParams {
  requestId: string;
  decision: PermissionDecision;
}

export interface ConfigSetParams {
  key: string;
  value: unknown;
}
export interface ConfigGetResult {
  key: string;
  value: unknown;
}

export interface ModelsListParams {
  providerId?: string;
}
export interface ModelsListResult {
  models: string[];
  provider: string;
}

export interface RunStartParams extends TurnOverrides {
  text: string;
  title?: string;
  projectFolder?: string;
  model?: string;
  executionMode?: string;
  permissionMode?: PermissionMode;
  acceptCommands?: string[];
  maxRepairTurns?: number;
}
export interface RunStartResult {
  sessionId: string;
  turnId: string;
  state: RunState;
  detail: string | null;
}

export interface EventsReplayParams {
  sessionId: string;
  afterSeq?: number;
}
export interface EventsReplayResult {
  events: CoreEvent[];
  truncated: boolean;
}

export interface SessionCompactParams {
  sessionId: string;
  instructions?: string;
  /** Model that writes the summary; default: the one the session was created with. */
  model?: string;
}
export interface SessionCompactResult {
  compacted: boolean;
  beforeTokens: number;
  afterTokens: number;
  summarizedMessages: number;
  reason?: string;
}

export interface MethodMap {
  initialize: [InitializeParams, InitializeResult];
  'session.create': [SessionCreateParams | undefined, SessionCreateResult];
  'session.resume': [SessionResumeParams, SessionResumeResult];
  'session.list': [Record<string, never> | undefined, SessionListResult];
  'session.messages': [{ sessionId: string }, { messages: HistoryMessage[] }];
  'session.rename': [{ sessionId: string; title: string }, Record<string, never>];
  'session.delete': [{ sessionId: string; onlyIfEmpty?: boolean }, { deleted: boolean }];
  'turn.send': [TurnSendParams, TurnSendResult];
  'session.compact': [SessionCompactParams, SessionCompactResult];
  'turn.cancel': [TurnCancelParams, TurnCancelResult];
  'permission.respond': [PermissionRespondParams, Record<string, never>];
  'config.set': [ConfigSetParams, { key: string }];
  'config.get': [{ key: string }, ConfigGetResult];
  'models.list': [ModelsListParams | undefined, ModelsListResult];
  'run.start': [RunStartParams, RunStartResult];
  'events.replay': [EventsReplayParams, EventsReplayResult];
  'agent.list': [{ sessionId: string }, { agents: AgentSummary[] }];
  'agent.cancel': [{ agentId: string }, { cancelled: boolean }];
}
export type CoreMethod = keyof MethodMap;

// ---- Events ----

export interface EventBase {
  sessionId: string;
  turnId: string | null;
  seq: number;
}

export type CoreEventBody =
  | { type: 'text_delta'; content: string }
  | { type: 'reasoning_delta'; content: string }
  | { type: 'tool_call'; tool: ToolCallInfo }
  | { type: 'tool_result'; id: string; content: string; isError: boolean; images?: ToolImage[] }
  | {
      type: 'tools_cancelled';
      tools: Array<{ id: string; name: string }>;
      reason: ToolsCancelReason;
    }
  | { type: 'status_update'; message: string }
  | {
      type: 'permission_request';
      requestId: string;
      tool: ToolCallInfo;
      risk: RiskLevel;
      suggestedScope?: string | null;
    }
  | { type: 'completion_update'; state: CompletionState; detail?: string | null }
  | {
      type: 'compaction';
      beforeTokens: number;
      afterTokens: number;
      summarizedMessages: number;
    }
  | { type: 'turn_complete'; tokenUsage?: TokenUsageWire | null }
  | { type: 'error'; error: string; tokenUsage?: TokenUsageWire | null }
  // Orchestrator mode. The envelope `sessionId` is the PARENT session for these four; a worker's
  // own text/tool events flow under its `agentSessionId`. agent_activity, agent_finished and
  // cost_update carry `turnId: null`, so only CoreClient.onEvent listeners see them.
  | {
      type: 'agent_started';
      agentId: string;
      parentSessionId: string;
      agentSessionId: string;
      role: AgentRole;
      model: string;
      task: string;
      profile?: string;
    }
  | { type: 'agent_activity'; agentId: string; kind: AgentActivityKind; summary: string }
  | {
      type: 'agent_finished';
      agentId: string;
      status: AgentStatus;
      summary: string;
      usage: TokenUsageWire | null;
      costUsd: number | null;
      elapsedMs: number;
    }
  | {
      type: 'cost_update';
      orchestratorUsd: number;
      workersUsd: number;
      savedEstimateUsd: number | null;
    };

export type CoreEvent = EventBase & CoreEventBody;
export type CoreEventType = CoreEventBody['type'];

/** Synthetic notification from the bridge when the live stream overflowed. */
export interface EventsLagged {
  type: 'events_lagged';
  skipped?: number;
}
export type CoreWireEvent = CoreEvent | EventsLagged;

/**
 * A message the core sent TO the client: a request when `id` is present
 * (answer via the transport's `respond`), otherwise a notification.
 */
export interface CoreRequest {
  id?: string | number;
  method: string;
  params?: unknown;
}

export interface CoreExitInfo {
  code: number | null;
  reason?: string;
}

export function isTerminalEvent(e: { type: string }): boolean {
  return e.type === 'turn_complete' || e.type === 'error';
}
