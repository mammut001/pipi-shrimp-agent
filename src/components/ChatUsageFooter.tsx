import { t } from '@/i18n';
import { formatTokenCount } from '@/utils/chat';
import { formatCostCompact } from '@/utils/pricing';
import { cacheLabel, usageText } from '@/utils/usageColors';
import { UsageBar } from './UsageBar';

interface ChatUsageFooterProps {
  input: number;
  output: number;
  /** Subset of input served from cache. */
  cached: number;
  cost: number;
}

/** One quiet line of coloured usage chips with a thin bar under it. */
export function ChatUsageFooter({ input, output, cached, cost }: ChatUsageFooterProps) {
  if (input + output <= 0) return null;
  const cachedPct = input > 0 ? Math.round((Math.min(cached, input) / input) * 100) : 0;
  return (
    <div className="px-4 py-1" data-testid="chat-usage-footer">
      <div className="flex items-center justify-center gap-2 text-[11px] tabular-nums">
        {cost > 0 && <span className={usageText.cost}>{formatCostCompact(cost)}</span>}
        {input > 0 && (
          <span className={usageText.input}>
            {formatTokenCount(input)} {t('chat.input')}
          </span>
        )}
        {output > 0 && (
          <span className={usageText.output}>
            {formatTokenCount(output)} {t('chat.output')}
          </span>
        )}
        {cachedPct > 0 && (
          <span className={usageText.cached}>
            {cachedPct}% {cacheLabel('cached')}
          </span>
        )}
      </div>
      <UsageBar input={input} output={output} cached={cached} className="mx-auto mt-0.5 h-[3px] max-w-[160px]" />
    </div>
  );
}
