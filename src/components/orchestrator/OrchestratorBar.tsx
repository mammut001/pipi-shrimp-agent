import { useEffect, useState } from 'react';

import { t } from '@/i18n';
import { isRunning, useOrchestratorStore, type OrchestratorMode, type OrchSession, type OrchWorker } from '@/store/orchestratorStore';
import { USAGE_CHIP, formatUsd } from './orchestratorTheme';

const MODES: OrchestratorMode[] = ['auto', 'on', 'off'];

function Pill({ tone, children, title }: { tone: string; children: React.ReactNode; title?: string }) {
  return (
    <span title={title} className={`rounded-full px-2 py-0.5 text-[11px] font-medium tabular-nums ring-1 ${tone}`}>
      {children}
    </span>
  );
}

function WorkerModelInput() {
  const workerModel = useOrchestratorStore((s) => s.workerModel);
  const setWorkerModel = useOrchestratorStore((s) => s.setWorkerModel);
  const [draft, setDraft] = useState(workerModel);
  useEffect(() => setDraft(workerModel), [workerModel]);
  const commit = () => {
    if (draft !== workerModel) setWorkerModel(draft);
  };
  return (
    <input
      value={draft}
      onChange={(e) => setDraft(e.target.value)}
      onBlur={commit}
      onKeyDown={(e) => e.key === 'Enter' && commit()}
      placeholder={t('orch.workerModelPlaceholder')}
      aria-label={t('orch.workerModelPlaceholder')}
      className="h-5 min-w-[6rem] flex-1 rounded-md bg-white px-1.5 text-[11px] text-[#2f251a] ring-1 ring-[#e9e9e7] outline-none focus:ring-[#c9c4bb]"
    />
  );
}

export function OrchestratorBar({
  session,
  workers,
  collapsed,
  onToggle,
}: {
  session: OrchSession | null;
  workers: OrchWorker[];
  collapsed: boolean;
  onToggle: () => void;
}) {
  const mode = useOrchestratorStore((s) => s.mode);
  const setMode = useOrchestratorStore((s) => s.setMode);
  const cost = session?.cost ?? null;
  const running = workers.filter(isRunning).length;
  return (
    <div className="flex min-h-[30px] flex-wrap items-center gap-x-2 gap-y-1 px-3 py-1.5" data-testid="orch-bar">
      <button
        type="button"
        onClick={onToggle}
        aria-expanded={!collapsed}
        aria-label={t(collapsed ? 'orch.expand' : 'orch.collapse')}
        className="text-[11px] text-[#8a8178] hover:text-[#2f251a]"
      >
        {collapsed ? '▸' : '▾'}
      </button>
      <span className="text-[10px] font-semibold uppercase tracking-[0.14em] text-[#8a8178]">{t('orch.eyebrow')}</span>
      <div role="group" aria-label={t('orch.eyebrow')} className="flex overflow-hidden rounded-md ring-1 ring-[#e9e9e7]">
        {MODES.map((m) => (
          <button
            key={m}
            type="button"
            aria-pressed={mode === m}
            title={t(`orch.mode.${m}Tip` as 'orch.mode.autoTip')}
            onClick={() => setMode(m)}
            className={`px-2 py-0.5 text-[11px] ${mode === m ? 'bg-[#2f251a] text-white' : 'bg-white text-[#57534e] hover:bg-[#f6f5f2]'}`}
          >
            {t(`orch.mode.${m}` as 'orch.mode.auto')}
          </button>
        ))}
      </div>
      {mode === 'on' && <WorkerModelInput />}
      {(cost || workers.length > 0) && (
      <div className="flex w-full flex-wrap items-center gap-1.5">
        {cost && (
          <>
            <Pill tone={USAGE_CHIP.input} title={t('orch.cost.orchestrator')}>
              {t('orch.cost.orchestrator')} {formatUsd(cost.orchestratorUsd)}
            </Pill>
            <Pill tone="bg-violet-50 text-violet-700 ring-violet-200" title={t('orch.cost.workers')}>
              {t('orch.cost.workers')} {formatUsd(cost.workersUsd)}
            </Pill>
            {(cost.savedEstimateUsd ?? 0) > 0 && (
              <Pill tone={USAGE_CHIP.saved} title={t('orch.cost.saved')}>
                {t('orch.cost.saved')} {formatUsd(cost.savedEstimateUsd as number)}
              </Pill>
            )}
          </>
        )}
        {workers.length > 0 && (
          <span className="text-[11px] tabular-nums text-[#57534e]">
            {t('orch.counter', { running, total: workers.length })}
          </span>
        )}
      </div>
      )}
    </div>
  );
}
