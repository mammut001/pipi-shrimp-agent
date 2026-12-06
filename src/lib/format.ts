import type { AgentRole } from '@/core/protocol';

export const roleLabel = (role: AgentRole): string => role;

/** 1234 -> "1.2k", 2_500_000 -> "2.5M". */
export function formatTokens(n: number): string {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)}k`;
  return `${(n / 1_000_000).toFixed(1)}M`;
}

export function formatUsd(v: number): string {
  if (v === 0) return '$0';
  if (v < 0.01) return `$${v.toFixed(4)}`;
  return `$${v.toFixed(2)}`;
}

/** "just now", "5m", "3h", "2d" like the CLI's `/sessions`. */
export function age(updatedMs: number, nowMs: number = Date.now()): string {
  const s = Math.max(0, Math.floor((nowMs - updatedMs) / 1000));
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

/** Last path component ("/a/b/app" -> "app"); "No folder" for none. */
export function folderName(folder: string | null | undefined): string {
  if (!folder) return 'No folder';
  const parts = folder.replace(/[\\/]+$/, '').split(/[\\/]/);
  return parts[parts.length - 1] || folder;
}

export function truncate(s: string, n: number): string {
  return s.length > n ? `${s.slice(0, n - 1)}…` : s;
}

/** `browser__playwright__browser_click` (a plugin's MCP tool) -> `browser_click`; built-ins unchanged. */
export function shortToolName(name: string): string {
  const parts = name.split('__');
  return parts.length >= 3 ? parts[parts.length - 1] : name;
}

/** The session-grant button: a plugin server's group (`browser__playwright__*`) is named by its plugin. */
export function sessionGrantLabel(scope: string | null): string {
  const m = scope ? /^(.+?)__.*__\*$/.exec(scope) : null;
  return m ? `Allow ${m[1]} actions for this session` : 'Allow for this session';
}

/** One line for a tool call: `execute_command ls -la`, `browser_click Sign in button`, else the raw arguments. */
export function toolSummary(name: string, args: string): string {
  const short = shortToolName(name);
  try {
    const v = JSON.parse(args) as Record<string, unknown>;
    const first = ['command', 'cmd', 'path', 'file_path', 'pattern', 'url', 'query', 'element', 'text']
      .map((k) => v[k])
      .find((x) => typeof x === 'string');
    if (typeof first === 'string') return `${short} ${first}`;
  } catch {
    // not JSON
  }
  return `${short} ${args}`;
}

/**
 * A plugin tool's result without the untrusted-data wrapper the core adds for the model. The note
 * under a cut reply (`[The reply was cut at ...]`) is kept; `read_cut_output` replies have the same wrapper.
 */
export function toolResultText(result: string): string {
  const m = /^\[(?:Output of|Bytes \d+ to \d+ of \d+ of the reply of|Lines of the reply of) [^\n]*\]\n<plugin-tool-output>\n([\s\S]*)\n<\/plugin-tool-output>(\n\[[^\n]*\])?$/.exec(result);
  return m ? m[1] + (m[2] ?? '') : result;
}
