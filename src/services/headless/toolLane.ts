/** Prompt/preview helpers shared by the legacy headless runner and the CLI-core agent runner. */

export function buildAllowedToolsSystemPrompt(basePrompt: string, allowedTools: string[]): string {
  const allowedSet = new Set(allowedTools);
  const hardRules = [
    '## Tool Lane Constraints',
    `- HARD RULE: you may call only these tools in this run: ${allowedTools.join(', ')}.`,
  ];

  if (!allowedSet.has('list_files')) {
    if (allowedSet.has('execute_command')) {
      hardRules.push('- HARD RULE: do not call list_files. It is disabled in this lane. Use execute_command with `ls -la` or `ls -la <path>` instead.');
    } else if (allowedSet.has('ssh_exec')) {
      hardRules.push('- HARD RULE: do not call list_files. It is disabled in this lane. Use ssh_exec with `ls -la` or `ls -la <path>` instead.');
    } else {
      hardRules.push('- HARD RULE: do not call list_files. It is disabled in this lane.');
    }
  }

  return `${basePrompt}\n\n${hardRules.join('\n')}`;
}

export function previewToolResult(content: string): string {
  const normalized = content.trim();
  if (!normalized) {
    return '(empty result)';
  }

  return normalized.length > 200
    ? `${normalized.slice(0, 200)}…`
    : normalized;
}
