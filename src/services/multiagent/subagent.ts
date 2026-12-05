/**
 * Subagent Executor
 *
 * Runs a subagent with isolated context.
 * Supports sync (await result) and async (background) modes.
 *
 * Based on Claude Code's src/tools/AgentTool/runAgent.ts
 */

import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { AgentContext, createChildContext, withAgentContext } from './agentContext';
import { useSettingsStore } from '@/store';
import {
  COORDINATOR_SYSTEM_PROMPT,
  WORKER_SYSTEM_PROMPT_ADDENDUM,
  COORDINATOR_TOOL_GUIDANCE,
} from '../orchestration/coordinatorPrompt';

export interface SubagentOptions {
  name: string;
  prompt: string;
  description: string;
  sessionId: string;
  parentContext: AgentContext;
  runInBackground?: boolean;
  model?: string;
  subagentType?: string;
}

export interface SubagentResult {
  agentId: string;
  content: string;
  success: boolean;
  error?: string;
}

export function resolveSubagentWorkingDirLabel(
  parentContext: Pick<AgentContext, 'workDir'>,
): string {
  const workDir = parentContext.workDir?.trim();
  return workDir && workDir.length > 0
    ? workDir
    : '[no bound working directory]';
}

/**
 * Run a subagent synchronously (await result).
 */
export async function runAgentSync(options: SubagentOptions): Promise<SubagentResult> {
  const agentId = `agent-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

  const context = createChildContext(options.parentContext, {
    agentId,
    sessionId: options.sessionId,
    name: options.name,
  });

  return withAgentContext(context, async () => {
    try {
      const apiConfig = useSettingsStore.getState().getActiveConfig();
      if (!apiConfig?.apiKey) {
        return { agentId, content: '', success: false, error: 'No API key configured' };
      }

      // Build subagent system prompt
      const systemPrompt = await buildSubagentPrompt(options);

      return await runLegacySubagent(options, agentId, apiConfig, systemPrompt);
    } catch (e) {
      return {
        agentId,
        content: '',
        success: false,
        error: e instanceof Error ? e.message : String(e),
      };
    }
  });
}

async function runLegacySubagent(
  options: SubagentOptions,
  agentId: string,
  apiConfig: { apiKey: string; model: string; baseUrl?: string; apiFormat?: string },
  systemPrompt: string,
): Promise<SubagentResult> {
  // Call the API with streaming
  const response = await invoke<any>('send_claude_sdk_chat_streaming', {
    messages: [{ role: 'user', content: options.prompt }],
    apiKey: apiConfig.apiKey,
    model: options.model || apiConfig.model,
    baseUrl: apiConfig.baseUrl || '',
    systemPrompt,
    allowBrowserTools: false,
    sessionId: `${options.sessionId}-sub-${agentId}`,
    apiFormat: apiConfig.apiFormat,
  });

  return {
    agentId,
    content: response.content || '',
    success: true,
  };
}

/**
 * Run a subagent in background (fire-and-forget with notification).
 */
export async function runAgentBackground(options: SubagentOptions): Promise<string> {
  const agentId = `agent-bg-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

  // Fire-and-forget
  (async () => {
    try {
      const result = await runAgentSync({
        ...options,
        runInBackground: false,
      });

      // Emit completion event
      const window = getCurrentWindow();
      await window.emit('subagent-complete', {
        agentId,
        sessionId: options.sessionId,
        content: result.content,
        success: result.success,
        error: result.error,
      });
    } catch (e) {
      const window = getCurrentWindow();
      await window.emit('subagent-error', {
        agentId,
        sessionId: options.sessionId,
        error: e instanceof Error ? e.message : String(e),
      });
    }
  })();

  return agentId;
}

/**
 * Build system prompt for a subagent.
 * When running in a swarm context, injects agent + team memory prompts.
 *
 * @param options - Subagent options including subagentType to determine prompt template
 * @returns Built system prompt string
 */
async function buildSubagentPrompt(options: SubagentOptions): Promise<string> {
  const isWorker = options.subagentType === 'worker';
  const isCoordinator = options.subagentType === 'coordinator';
  const workingDirLabel = resolveSubagentWorkingDirLabel(options.parentContext);

  let base: string;

  if (isCoordinator) {
    // Coordinator gets the full coordinator prompt
    base = `${COORDINATOR_SYSTEM_PROMPT}

${COORDINATOR_TOOL_GUIDANCE}

## Current Context

Working directory: ${workingDirLabel}
Session ID: ${options.sessionId}
Agent: ${options.name}
Role: Coordinator

## Assigned Task

${options.prompt}`;
  } else if (isWorker) {
    // Worker gets role-specific prompt + worker addendum
    base = `You are a specialized AI assistant working on a specific task.

${WORKER_SYSTEM_PROMPT_ADDENDUM}

## Your Assigned Task

**Description:** ${options.description}

**Prompt:**
${options.prompt}

## Context
Working directory: ${workingDirLabel}
Agent name: ${options.name}
`;
  } else {
    // Default prompt for generic subagents
    base = `You are a specialized AI assistant working on a specific task.

## Your Role
${options.description}

## Task
${options.prompt}

## Instructions
1. Focus only on the task described above
2. Provide a complete, self-contained response
3. If you need to use tools, use them to complete the task
4. Summarize your findings or work at the end

## Context
Working directory: ${workingDirLabel}
`;
  }

  return base;
}
