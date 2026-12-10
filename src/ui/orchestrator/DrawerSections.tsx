import { useLayoutEffect, useRef, type ReactNode } from 'react';

import { t } from './strings';
import type { OrchWorker, TranscriptItem } from '@/store/orchestrator';
import { USAGE_CHIP } from './orchestratorTheme';

/** `grow`: the section takes the drawer's remaining height (its content scrolls inside it). */
export function Section({ title, children, grow = false }: { title: string; children: ReactNode; grow?: boolean }) {
  return (
    <section className={grow ? 'mb-3 flex min-h-[8rem] flex-1 flex-col' : 'mb-3 shrink-0'}>
      <h4 className="mb-1 text-[10px] font-semibold uppercase tracking-[0.14em] text-[#8a8178]">{title}</h4>
      {children}
    </section>
  );
}

export const Empty = ({ text }: { text: string }) => <p className="text-[11px] italic text-[#a8a29e]">{text}</p>;

/** Scrolls to the bottom on change, but only if the user was already at the bottom. */
function useStickyBottom(dep: unknown) {
  const ref = useRef<HTMLDivElement>(null);
  const atBottom = useRef(true);
  useLayoutEffect(() => {
    const el = ref.current;
    if (el && atBottom.current) el.scrollTop = el.scrollHeight;
  }, [dep]);
  const onScroll = () => {
    const el = ref.current;
    if (el) atBottom.current = el.scrollHeight - el.scrollTop - el.clientHeight < 8;
  };
  return { ref, onScroll };
}

export function ActivityTimeline({ w }: { w: OrchWorker }) {
  const { ref, onScroll } = useStickyBottom(w.activity.length);
  if (w.activity.length === 0) return <Empty text={t('orch.drawer.noActivity')} />;
  return (
    <div ref={ref} onScroll={onScroll} className="max-h-44 overflow-y-auto" data-testid="orch-activity">
      <ol className="space-y-0.5 border-l border-[#e9e9e7] pl-2">
        {w.activity.map((a, i) => (
          <li key={i} className="text-[11px] text-[#57534e]">
            <span className="mr-1 text-[#a8a29e]">{a.kind}</span>
            {a.summary}
          </li>
        ))}
      </ol>
    </div>
  );
}

function ToolCard({ item }: { item: Extract<TranscriptItem, { kind: 'tool' }> }) {
  return (
    <details className={`rounded-lg px-2 py-1 text-[11px] ring-1 ${item.isError ? 'bg-red-50 ring-red-200' : 'bg-[#faf9f7] ring-[#e9e9e7]'}`}>
      <summary className="cursor-pointer truncate font-medium text-[#2f251a]">
        {item.name} <span className="font-normal text-[#8a8178]">{item.args.slice(0, 60)}</span>
      </summary>
      <pre className="mt-1 whitespace-pre-wrap break-words text-[10px] text-[#57534e]">{item.args}</pre>
      {item.result !== null && (
        <pre className={`mt-1 whitespace-pre-wrap break-words text-[10px] ${item.isError ? 'text-red-700' : 'text-[#2f251a]'}`}>
          {item.result}
        </pre>
      )}
    </details>
  );
}

export function Transcript({ w }: { w: OrchWorker }) {
  const { ref, onScroll } = useStickyBottom(w.transcript);
  if (w.transcript.length === 0) return <Empty text={t('orch.drawer.noTranscript')} />;
  return (
    <div ref={ref} onScroll={onScroll} className="min-h-0 flex-1 space-y-1 overflow-y-auto" data-testid="orch-transcript">
      {w.transcript.map((item, i) =>
        item.kind === 'text' ? (
          <p key={i} className="whitespace-pre-wrap break-words text-[11px] text-[#2f251a]">
            {item.text}
          </p>
        ) : (
          <ToolCard key={item.id} item={item} />
        ),
      )}
    </div>
  );
}

export function UsageChips({ w }: { w: OrchWorker }) {
  const u = w.usage;
  if (!u) return <Empty text={t('orch.drawer.noUsage')} />;
  const cached = u.cacheReadTokens ?? 0;
  const pct = u.inputTokens > 0 ? Math.round((cached / u.inputTokens) * 100) : 0;
  const chip = (tone: string, label: string) => (
    <span className={`rounded-full px-2 py-0.5 text-[11px] tabular-nums ring-1 ${tone}`}>{label}</span>
  );
  return (
    <div className="flex flex-wrap gap-1.5">
      {chip(USAGE_CHIP.input, `${t('orch.usage.input')} ${u.inputTokens.toLocaleString()}`)}
      {chip(USAGE_CHIP.output, `${t('orch.usage.output')} ${u.outputTokens.toLocaleString()}`)}
      {cached > 0 && chip(USAGE_CHIP.cached, `${t('orch.usage.cached')} ${cached.toLocaleString()} (${pct}%)`)}
    </div>
  );
}
