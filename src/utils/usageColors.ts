import { getCurrentLocale } from '@/i18n';

/**
 * One place for the usage colour vocabulary:
 * input = sky, output = emerald, cached = violet, cost = amber, saved = teal.
 * Full class strings so Tailwind keeps them.
 */
export const usageText = {
  input: 'text-sky-600',
  output: 'text-emerald-600',
  cached: 'text-violet-600',
  cost: 'text-amber-600',
  saved: 'text-teal-600',
  total: 'text-gray-900',
} as const;

export const usageBg = {
  input: 'bg-sky-500',
  output: 'bg-emerald-500',
  cached: 'bg-violet-500',
} as const;

export const usageTile = {
  input: 'bg-sky-50 ring-sky-100',
  output: 'bg-emerald-50 ring-emerald-100',
  cached: 'bg-violet-50 ring-violet-100',
  cost: 'bg-amber-50 ring-amber-100',
  saved: 'bg-teal-50 ring-teal-100',
} as const;

export type UsageKind = keyof typeof usageTile;

const cachedSavedLabels = {
  'en-US': { cached: 'Cached', saved: 'Saved' },
  'zh-CN': { cached: '缓存命中', saved: '节省' },
} as const;

/** Labels for the two kinds with no i18n key yet (owner of locales can migrate). */
export function cacheLabel(kind: 'cached' | 'saved'): string {
  return cachedSavedLabels[getCurrentLocale() === 'zh-CN' ? 'zh-CN' : 'en-US'][kind];
}
