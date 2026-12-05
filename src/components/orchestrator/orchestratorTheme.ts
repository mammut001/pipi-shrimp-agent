/** Shared state -> colour/glyph mapping for the orchestrator UI (pure). */
import type { AgentRole, AgentStatus } from '@/services/core/protocol';

export interface StatusTheme {
  /** Glyph shown in the node and badge, so state never relies on colour alone. */
  glyph: string;
  /** Hex used by the SVG graph. */
  hex: string;
  badge: string;
  /** Tailwind text colour for the status. */
  text: string;
}

export const STATUS_THEME: Record<AgentStatus, StatusTheme> = {
  running: { glyph: '…', hex: '#4f46e5', badge: 'bg-indigo-50 text-indigo-700 ring-indigo-200', text: 'text-indigo-700' },
  done: { glyph: '✓', hex: '#059669', badge: 'bg-emerald-50 text-emerald-700 ring-emerald-200', text: 'text-emerald-700' },
  failed: { glyph: '✕', hex: '#dc2626', badge: 'bg-red-50 text-red-700 ring-red-200', text: 'text-red-700' },
  timed_out: { glyph: '◔', hex: '#dc2626', badge: 'bg-red-50 text-red-700 ring-red-200', text: 'text-red-700' },
  cancelled: { glyph: '–', hex: '#94a3b8', badge: 'bg-slate-100 text-slate-600 ring-slate-200', text: 'text-slate-600' },
};

export interface RoleTheme {
  hex: string;
  chip: string;
}

export const ROLE_THEME: Record<AgentRole, RoleTheme> = {
  explore: { hex: '#0ea5e9', chip: 'bg-sky-50 text-sky-700 ring-sky-200' },
  code: { hex: '#8b5cf6', chip: 'bg-violet-50 text-violet-700 ring-violet-200' },
  review: { hex: '#f59e0b', chip: 'bg-amber-50 text-amber-700 ring-amber-200' },
  general: { hex: '#64748b', chip: 'bg-slate-100 text-slate-600 ring-slate-200' },
};

/** Usage / cost vocabulary: input sky, output emerald, cached violet, cost amber, saved teal. */
export const USAGE_CHIP = {
  input: 'bg-sky-50 text-sky-700 ring-sky-200',
  output: 'bg-emerald-50 text-emerald-700 ring-emerald-200',
  cached: 'bg-violet-50 text-violet-700 ring-violet-200',
  cost: 'bg-amber-50 text-amber-700 ring-amber-200',
  saved: 'bg-teal-50 text-teal-700 ring-teal-200',
} as const;

export const statusTheme = (s: AgentStatus): StatusTheme => STATUS_THEME[s] ?? STATUS_THEME.cancelled;
export const roleTheme = (r: AgentRole): RoleTheme => ROLE_THEME[r] ?? ROLE_THEME.general;

/** CJK, fullwidth forms and emoji take two columns, everything else one. */
function cellWidth(cp: number): number {
  return (cp >= 0x1100 && cp <= 0x115f) ||
    (cp >= 0x2e80 && cp <= 0xa4cf) ||
    (cp >= 0xac00 && cp <= 0xd7a3) ||
    (cp >= 0xf900 && cp <= 0xfaff) ||
    (cp >= 0xff00 && cp <= 0xff60) ||
    (cp >= 0xffe0 && cp <= 0xffe6) ||
    cp >= 0x1f300
    ? 2
    : 1;
}

/**
 * Collapse whitespace and cut to `max` columns (not characters): a Chinese task description must not
 * run past the SVG as twice the width of the same number of letters. Cuts on code points, adds an ellipsis.
 */
export function truncate(text: string, max: number): string {
  const cps = Array.from(text.replace(/\s+/g, ' ').trim());
  const total = cps.reduce((n, c) => n + cellWidth(c.codePointAt(0) ?? 0), 0);
  if (total <= max) return cps.join('');
  let used = 0;
  let out = '';
  for (const c of cps) {
    const w = cellWidth(c.codePointAt(0) ?? 0);
    if (used + w > max - 1) break;
    out += c;
    used += w;
  }
  return `${out}…`;
}

/** 4 decimals under 1 USD, else 2. */
export function formatUsd(n: number): string {
  return `$${n < 1 ? n.toFixed(4) : n.toFixed(2)}`;
}

export function formatElapsed(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(total / 60);
  const s = total % 60;
  return m > 0 ? `${m}m ${String(s).padStart(2, '0')}s` : `${s}s`;
}
