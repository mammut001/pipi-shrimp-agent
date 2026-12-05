import { useEffect, useMemo } from 'react';

import {
  isRunning,
  loadOrchestratorConfig,
  orderedWorkers,
  selectChatOrchestrator,
  showsOrchestratorGraph,
  useOrchestratorStore,
} from '@/store/orchestratorStore';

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

/** What the orchestrator section and the chat chip both need: the session, its workers and whether to show at all. */
export function useOrchestratorView(chatSessionId: string) {
  const session = useOrchestratorStore((s) => selectChatOrchestrator(s, chatSessionId));
  const mode = useOrchestratorStore((s) => s.mode);
  const config = useOrchestratorStore((s) => s.orchestratorConfig);
  const workers = useMemo(() => orderedWorkers(session), [session]);
  useLoadedConfig(mode !== 'off');
  return {
    session,
    workers,
    mode,
    running: workers.filter(isRunning).length,
    visible: showsOrchestratorGraph(mode, workers.length, config),
  };
}
