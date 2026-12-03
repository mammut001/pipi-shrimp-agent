/**
 * Which AutoResearch agent turns may run through the CLI core.
 *
 * See docs/design/autoresearch-core-routing.md. The Rust ToolExecutor only
 * exposes the tools in CORE_EXPOSED_TOOLS, and the core has no per-call hook,
 * so anything AutoResearch relies on beyond "run the model with these exposed
 * tools" must stay on the legacy path rather than be silently dropped:
 *
 *  - rewriteToolArguments: maps experimentDir paths onto the iteration code
 *    checkout. The core executes arguments verbatim.
 *  - allowToolExecution: the stateful tool-lane gate (phase ordering). The core
 *    cannot veto a single call with a model-visible `tool_disabled` result.
 *  - non-exposed tools: get_current_workspace (TS-only synthetic tool) and the
 *    ssh_* family (SSH mode).
 *
 * Keep CORE_EXPOSED_TOOLS in sync with EXPOSED_TOOLS in
 * src-tauri/crates/pipishrimp-runtime/src/tools.rs (a test pins it against the
 * AutoResearch local tool catalog).
 */
import type { HeadlessAgentRunnerInput } from '@/services/headless/agentRunner';

export const CORE_EXPOSED_TOOLS: readonly string[] = [
  'read_file',
  'list_files',
  'path_exists',
  'search_files',
  'glob_search',
  'grep_files',
  'write_file',
  'create_directory',
  'execute_command',
];

/** null = eligible. Only called for toolExecutionSource === 'autoresearch_phase'. */
export function autoResearchCoreIneligibleReason(
  input: HeadlessAgentRunnerInput,
): string | null {
  if (input.rewriteToolArguments) {
    return 'autoresearch: rewriteToolArguments (iteration path mapping not expressible in core)';
  }
  if (input.allowToolExecution) {
    return 'autoresearch: allowToolExecution (tool-lane gate cannot run inside core)';
  }
  const tools = input.allowedTools;
  if (!tools || tools.length === 0) {
    return 'autoresearch: requires an explicit non-empty allowedTools list';
  }
  const missing = tools.filter((t) => !CORE_EXPOSED_TOOLS.includes(t));
  if (missing.length > 0) {
    return `autoresearch: tools not exposed by core: ${missing.join(', ')}`;
  }
  if (input.permissionMode !== 'bypass') {
    return 'autoresearch: requires permissionMode=bypass (autonomous run)';
  }
  if (!input.workDir) return 'autoresearch: workDir required';
  return null;
}
