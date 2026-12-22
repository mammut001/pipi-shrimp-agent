import { useEffect } from 'react';

import { t } from './strings';
import { getClient, useApp } from '@/store/app';
import { isRunning, useOrchestratorStore } from '@/store/orchestrator';
import { ActivityTimeline, Empty, Section, Transcript, UsageChips } from './DrawerSections';
import { formatElapsed, formatUsd, roleTheme, statusTheme } from './orchestratorTheme';
import { useElapsed } from './useElapsed';

function DrawerBody({ coreSessionId, agentId }: { coreSessionId: string; agentId: string }) {
  const w = useOrchestratorStore((s) => s.sessions[coreSessionId]?.workers[agentId]);
  const select = useOrchestratorStore((s) => s.select);
  const elapsed = useElapsed(w ?? { status: 'cancelled', startedAtMs: 0, elapsedMs: 0 });
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing || e.keyCode === 229 || useApp.getState().settingsOpen) return;
      select(null);
    };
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
      className="orch-slide flex h-full min-h-0 flex-col overflow-y-auto border-t border-[#e9e9e7] p-3"
    >
      <button
        type="button"
        onClick={() => select(null)}
        className="mb-2 self-start rounded-md px-1.5 py-0.5 text-[11px] text-[#57534e] hover:bg-[#f6f5f2] hover:text-[#2f251a]"
      >
        {'← '}
        {t('orch.drawer.back')}
      </button>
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
      </header>
      <Section title={t('orch.drawer.task')}>
        <p className="max-h-28 overflow-y-auto whitespace-pre-wrap break-words text-xs text-[#2f251a]" data-testid="drawer-task">
          {w.task}
        </p>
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
      <Section title={t('orch.drawer.transcript')} grow>
        <Transcript w={w} />
      </Section>
      <Section title={t('orch.drawer.summary')}>
        {w.summary ? (
          <p className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words text-xs text-[#2f251a]" data-testid="drawer-summary">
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
          onClick={() => void getClient().cancelAgent(w.agentId).catch(() => undefined)}
          className="mt-auto self-start rounded-lg bg-red-50 px-3 py-1 text-xs font-medium text-red-700 ring-1 ring-red-200 hover:bg-red-100"
        >
          {t('orch.drawer.cancel')}
        </button>
      )}
    </aside>
  );
}

/** Inline details for the selected worker of this session; renders nothing when none is selected. */
export function WorkerDrawer({ sessionId }: { sessionId: string }) {
  const selected = useOrchestratorStore((s) => s.selected);
  if (!selected || selected.coreSessionId !== sessionId) return null;
  return <DrawerBody coreSessionId={sessionId} agentId={selected.agentId} />;
}
