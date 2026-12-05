import { useMemo, useState } from 'react';

import { setOrchestrator } from '@/store/app';
import { isRunning, orchestratorOn, orderedWorkers, useOrchestratorStore } from '@/store/orchestrator';
import { ModelPicker } from './ModelPicker';
import { OrchestratorGraph } from './OrchestratorGraph';
import { WorkerDrawer } from './WorkerDrawer';
import { formatUsd, truncate } from './orchestratorTheme';
import { t } from './strings';

/**
 * The CLI's agents panel: orchestrator on/off (the shared `[orchestrator]` config), the sub-agent
 * model, the cost split, and the fan-out graph or one worker's live details.
 */
export function AgentsPanel({ sessionId }: { sessionId: string | null }) {
  const config = useOrchestratorStore((s) => s.orchestratorConfig);
  const session = useOrchestratorStore((s) => (sessionId ? (s.sessions[sessionId] ?? null) : null));
  const detail = useOrchestratorStore(
    (s) => !!sessionId && s.selected?.coreSessionId === sessionId && !!s.sessions[sessionId]?.workers[s.selected.agentId],
  );
  const workers = useMemo(() => orderedWorkers(session), [session]);
  const [subsOpen, setSubsOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const on = orchestratorOn(config);
  const cost = session?.cost ?? null;
  const running = workers.filter(isRunning).length;

  const toggle = async () => {
    setError(null);
    try {
      await setOrchestrator(!on);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <aside className="flex h-full w-[340px] shrink-0 flex-col border-l border-stone-200 bg-white" data-testid="agents-panel">
      <div className="flex items-center gap-2 border-b border-stone-200 px-3 py-2">
        <span className="text-[11px] font-semibold uppercase tracking-[0.14em] text-stone-500">Agents</span>
        <button
          type="button"
          onClick={() => void toggle()}
          aria-pressed={on}
          className={`ml-auto rounded-md px-2 py-0.5 text-xs ring-1 ${on ? 'bg-stone-900 text-white ring-stone-900' : 'bg-white text-stone-600 ring-stone-200 hover:bg-stone-50'}`}
        >
          {on ? 'Orchestrator on' : 'Orchestrator off'}
        </button>
      </div>
      {error && <p className="px-3 py-1 text-xs text-red-600">{error}</p>}
      <div className="flex flex-wrap items-center gap-1.5 px-3 py-2 text-[11px] text-stone-600">
        {on && (
          <button
            type="button"
            onClick={() => setSubsOpen((o) => !o)}
            data-testid="orch-subs-model"
            className="rounded-md px-1.5 py-0.5 ring-1 ring-stone-200 hover:bg-stone-50"
          >
            {t('orch.subsModel', { model: config?.defaultWorkerModel ? truncate(config.defaultWorkerModel, 20) : t('orch.inherit') })}
          </button>
        )}
        {cost && (
          <span className="tabular-nums">
            main {formatUsd(cost.orchestratorUsd)} · workers {formatUsd(cost.workersUsd)}
            {(cost.savedEstimateUsd ?? 0) > 0 && ` · saved ${formatUsd(cost.savedEstimateUsd as number)}`}
          </span>
        )}
        {workers.length > 0 && <span className="tabular-nums">{t('orch.counter', { running, total: workers.length })}</span>}
      </div>
      {on && subsOpen && (
        <div className="px-3 pb-2">
          <ModelPicker slot={{ kind: 'subs' }} name={t('orch.subs')} current={config?.defaultWorkerModel ?? null} onClose={() => setSubsOpen(false)} />
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-y-auto">
        {sessionId && detail ? (
          <WorkerDrawer sessionId={sessionId} />
        ) : on || workers.length > 0 ? (
          <OrchestratorGraph session={session} />
        ) : (
          <p className="px-3 py-6 text-sm text-stone-500">
            Orchestrator mode is off. Turn it on (or type <code>/orchestrate</code>) to let the main agent delegate reading and
            coding to cheaper worker agents.
          </p>
        )}
      </div>
    </aside>
  );
}
