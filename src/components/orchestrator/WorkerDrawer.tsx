import { useEffect } from 'react';

import { t } from '@/i18n';
import { cancelOrchestratorWorker } from '@/services/core/orchestratorFeed';
import { isRunning, useOrchestratorStore } from '@/store/orchestratorStore';
import { ActivityTimeline, Empty, Section, Transcript, UsageChips } from './DrawerSections';
import { formatElapsed, formatUsd, roleTheme, statusTheme } from './orchestratorTheme';
import { useElapsed } from './useElapsed';

function DrawerBody({ coreSessionId, agentId }: { coreSessionId: string; agentId: string }) {
  const w = useOrchestratorStore((s) => s.sessions[coreSessionId]?.workers[agentId]);
  const select = useOrchestratorStore((s) => s.select);
  const elapsed = useElapsed(w ?? { status: 'cancelled', startedAtMs: 0, elapsedMs: 0 });
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && select(null);
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [select]);
  if (!w) return null;
  const st = statusTheme(w.status);
  const running = isRunning(w);
  return (
    <aside
      role="complementary"
      aria-label={w.profile ?? t(`orch.role.${w.role}` as 'orch.role.general')}
      data-testid="worker-drawer"
      className="orch-slide absolute inset-y-0 right-0 z-10 flex w-[360px] max-w-full flex-col overflow-y-auto rounded-l-[18px] bg-white p-3 shadow-[0_8px_24px_rgba(15,23,42,0.045)] ring-1 ring-[#e9e9e7]"
    >
      <header className="mb-3 flex flex-wrap items-center gap-1.5">
        <span className={`rounded-full px-2 py-0.5 text-[11px] font-medium ring-1 ${roleTheme(w.role).chip}`}>
          {w.profile ?? t(`orch.role.${w.role}` as 'orch.role.general')}
        </span>
        {w.profile && (
          <span className="rounded-full px-2 py-0.5 text-[11px] text-[#8a8178] ring-1 ring-[#e9e9e7]" data-testid="drawer-role">
            {t(`orch.role.${w.role}` as 'orch.role.general')}
          </span>
        )}
        <span className="truncate text-[11px] text-[#8a8178]">{w.model}</span>
        <span className={`rounded-full px-2 py-0.5 text-[11px] font-medium ring-1 ${st.badge}`} data-testid="drawer-status">
          {st.glyph} {t(`orch.status.${w.status}` as 'orch.status.done')}
        </span>
        <span className="text-[11px] tabular-nums text-[#57534e]">{formatElapsed(elapsed)}</span>
        {w.costUsd != null && <span className="text-[11px] tabular-nums text-amber-700">{formatUsd(w.costUsd)}</span>}
        <button
          type="button"
          onClick={() => select(null)}
          aria-label={t('orch.drawer.close')}
          className="ml-auto rounded-md px-1.5 text-[#8a8178] hover:bg-[#f6f5f2] hover:text-[#2f251a]"
        >
          ✕
        </button>
      </header>
      <Section title={t('orch.drawer.task')}>
        <p className="whitespace-pre-wrap break-words text-xs text-[#2f251a]">{w.task}</p>
      </Section>
      <Section title={t('orch.drawer.now')}>
        {w.lastActivity ? (
          <p className="flex items-center gap-1.5 text-xs text-[#2f251a]">
            {running && <span className="orch-breathe h-1.5 w-1.5 rounded-full bg-indigo-500" aria-hidden />}
            {w.lastActivity}
          </p>
        ) : (
          <Empty text={t('orch.drawer.noNow')} />
        )}
      </Section>
      <Section title={t('orch.drawer.activity')}>
        <ActivityTimeline w={w} />
      </Section>
      <Section title={t('orch.drawer.transcript')}>
        <Transcript w={w} />
      </Section>
      <Section title={t('orch.drawer.summary')}>
        {w.summary ? (
          <p className="whitespace-pre-wrap break-words text-xs text-[#2f251a]" data-testid="drawer-summary">
            {w.summary}
          </p>
        ) : (
          <Empty text={t('orch.drawer.noSummary')} />
        )}
      </Section>
      <Section title={t('orch.drawer.usage')}>
        <UsageChips w={w} />
      </Section>
      {running && (
        <button
          type="button"
          onClick={() => void cancelOrchestratorWorker(w.agentId)}
          className="mt-auto self-start rounded-lg bg-red-50 px-3 py-1 text-xs font-medium text-red-700 ring-1 ring-red-200 hover:bg-red-100"
        >
          {t('orch.drawer.cancel')}
        </button>
      )}
    </aside>
  );
}

/** Overlay for the selected worker of this chat; renders nothing when none is selected. */
export function WorkerDrawer({ chatSessionId }: { chatSessionId: string }) {
  const selected = useOrchestratorStore((s) => s.selected);
  const core = useOrchestratorStore((s) => s.chatToCore[chatSessionId]);
  if (!selected || !core || selected.coreSessionId !== core) return null;
  return <DrawerBody coreSessionId={core} agentId={selected.agentId} />;
}
