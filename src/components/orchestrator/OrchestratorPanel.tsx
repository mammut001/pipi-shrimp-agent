import { useEffect, useMemo, useState } from 'react';

import {
  loadOrchestratorConfig,
  orderedWorkers,
  selectChatOrchestrator,
  showsOrchestratorGraph,
  useOrchestratorStore,
} from '@/store/orchestratorStore';
import { OrchestratorBar } from './OrchestratorBar';
import { OrchestratorGraph } from './OrchestratorGraph';

/** Read the persisted orchestrator config once per mount when the CLI core is in use (best effort). */
function useLoadedConfig(enabled: boolean) {
  useEffect(() => {
    if (!enabled || useOrchestratorStore.getState().orchestratorConfig) return;
    void (async () => {
      try {
        const seam = await import('@/services/core/cliCoreSeam');
        if (!seam.shouldUseCliCore()) return;
        await loadOrchestratorConfig(await seam.getSharedCoreClient());
      } catch {
        // no core reachable (plain browser, sidecar down): ghosts fall back to the four roles
      }
    })();
  }, [enabled]);
}

/** Slim bar + worker graph strip for one chat session. */
export function OrchestratorPanel({ chatSessionId }: { chatSessionId: string }) {
  const session = useOrchestratorStore((s) => selectChatOrchestrator(s, chatSessionId));
  const mode = useOrchestratorStore((s) => s.mode);
  const config = useOrchestratorStore((s) => s.orchestratorConfig);
  const workers = useMemo(() => orderedWorkers(session), [session]);
  const [collapsed, setCollapsed] = useState(false);
  useLoadedConfig(mode !== 'off');
  return (
    <div className="shrink-0 border-b border-[#e9e9e7] bg-white/80" data-testid="orchestrator-panel">
      <OrchestratorBar session={session} workers={workers} collapsed={collapsed} onToggle={() => setCollapsed((c) => !c)} />
      {!collapsed && showsOrchestratorGraph(mode, workers.length, config) && <OrchestratorGraph session={session} />}
    </div>
  );
}
