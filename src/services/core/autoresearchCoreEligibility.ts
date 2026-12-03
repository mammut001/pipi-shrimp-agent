/**
 * Which AutoResearch agent turns may run through the CLI core.
 *
 * See docs/design/autoresearch-core-routing.md. What AutoResearch relies on
 * beyond "run the model with these exposed tools" is carried by the protocol:
 *
 *  - rewriteToolArguments (experimentDir -> iteration code checkout): the
 *    declarative prefix rule travels as `pathRewrites` (applied by the core
 *    before gate / permission / execution); the full legacy function also runs
 *    from the `tool.gate` handler. A turn that has the function but no declared
 *    `pathRewrites` stays on legacy.
 *  - allowToolExecution (stateful tool-lane gate): answered per call over the
 *    core -> client `tool.gate` request; a denial reaches the model as the same
 *    `tool_disabled` JSON result. The core fails closed.
 *  - get_current_workspace: a core tool.
 *  - SSH mode tools (ssh_exec / ssh_read_file / ssh_upload_file) stay legacy:
 *    they take the password/identity as call arguments, which the core would
 *    persist in its session store and replay buffer.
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
  'get_current_workspace',
];

/** null = eligible. Only called for toolExecutionSource === 'autoresearch_phase'. */
export function autoResearchCoreIneligibleReason(
  input: HeadlessAgentRunnerInput,
): string | null {
  if (input.rewriteToolArguments && !input.pathRewrites?.length) {
    return 'autoresearch: rewriteToolArguments without declarative pathRewrites';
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
