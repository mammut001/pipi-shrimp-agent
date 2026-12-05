import type { ToolRequest } from '../../services/StreamingToolExecutor';
import type { ToolBatchExecutionDeps } from './chatToolExecution';

type AgentContext = NonNullable<ReturnType<ToolBatchExecutionDeps['getCurrentAgentContext']>>;

export function resolveParentAgentContext(
  deps: ToolBatchExecutionDeps,
  sessionId: string,
  workDir: string | null,
): AgentContext {
  return deps.getCurrentAgentContext() || {
    agentId: 'main',
    sessionId,
    workDir: workDir || undefined,
    toolPool: [],
    metadata: {},
  };
}

export async function executeAgentTool(
  _tool: ToolRequest,
  effectiveArgs: string,
  activeSessionId: string,
  workDir: string | null,
  deps: ToolBatchExecutionDeps,
): Promise<string> {
  let args: Record<string, any>;
  try {
    args = JSON.parse(effectiveArgs);
  } catch (error) {
    deps.uiStore.getState().addNotification('error', 'Invalid agent tool arguments', activeSessionId);
    return `Error: Failed to parse agent_tool arguments: ${error instanceof Error ? error.message : String(error)}`;
  }

  if (args.run_in_background) {
    const agentId = await deps.runAgentBackground({
      name: args.name || 'background-agent',
      prompt: args.prompt,
      description: args.description || 'Background agent task',
      sessionId: activeSessionId,
      parentContext: resolveParentAgentContext(deps, activeSessionId, workDir),
      runInBackground: true,
      model: args.model,
    });
    return `Background agent started with ID: ${agentId}. Results will be delivered via task notification.`;
  }

  const result = await deps.runAgentSync({
    name: args.name || 'subagent',
    prompt: args.prompt,
    description: args.description || 'Subagent task',
    sessionId: activeSessionId,
    parentContext: resolveParentAgentContext(deps, activeSessionId, workDir),
    model: args.model,
  });

  return result.success ? result.content : `Error: ${result.error}`;
}
