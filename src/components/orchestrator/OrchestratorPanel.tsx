import { useState } from 'react';

import { OrchestratorBar } from './OrchestratorBar';
import { OrchestratorGraph } from './OrchestratorGraph';
import { WorkerDrawer } from './WorkerDrawer';
import { useOrchestratorView } from './useOrchestratorView';
import { useOrchestratorStore } from '@/store/orchestratorStore';

/** Card for the right panel: control bar, then the worker graph or (after a node click) that worker's details inline. */
export function OrchestratorPanel({ chatSessionId }: { chatSessionId: string }) {
  const { session, workers, visible } = useOrchestratorView(chatSessionId);
  const detail = useOrchestratorStore((s) => !!session && s.selected?.coreSessionId === session.coreSessionId && !!s.sessions[session.coreSessionId]?.workers[s.selected.agentId]);
  const [collapsed, setCollapsed] = useState(false);
  return (
    <div className="mx-3 mb-2 overflow-hidden rounded-xl border border-gray-200/60 bg-white shadow-sm" data-testid="orchestrator-panel">
      <OrchestratorBar session={session} workers={workers} collapsed={collapsed} onToggle={() => setCollapsed((c) => !c)} />
      {!collapsed && (detail ? <WorkerDrawer chatSessionId={chatSessionId} /> : visible && <OrchestratorGraph session={session} />)}
    </div>
  );
}

/** The right-panel section: renders nothing unless the orchestrator is relevant (mode on, workers, or enabled config). */
export function OrchestratorSection({ chatSessionId }: { chatSessionId: string }) {
  const { visible } = useOrchestratorView(chatSessionId);
  return visible ? <OrchestratorPanel chatSessionId={chatSessionId} /> : null;
}
