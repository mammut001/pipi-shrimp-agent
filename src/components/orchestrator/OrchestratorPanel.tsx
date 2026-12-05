import { useMemo, useState } from 'react';

import { t } from '@/i18n';
import { orderedWorkers, selectChatOrchestrator, useOrchestratorStore } from '@/store/orchestratorStore';
import { OrchestratorBar } from './OrchestratorBar';
import { OrchestratorGraph } from './OrchestratorGraph';

/** Slim bar + worker graph strip for one chat session. */
export function OrchestratorPanel({ chatSessionId }: { chatSessionId: string }) {
  const session = useOrchestratorStore((s) => selectChatOrchestrator(s, chatSessionId));
  const mode = useOrchestratorStore((s) => s.mode);
  const workers = useMemo(() => orderedWorkers(session), [session]);
  const [collapsed, setCollapsed] = useState(false);
  return (
    <div className="shrink-0 border-b border-[#e9e9e7] bg-white/80" data-testid="orchestrator-panel">
      <OrchestratorBar session={session} workers={workers} collapsed={collapsed} onToggle={() => setCollapsed((c) => !c)} />
      {!collapsed && session && workers.length > 0 && <OrchestratorGraph session={session} />}
      {!collapsed && workers.length === 0 && mode === 'on' && (
        <p className="px-3 pb-2 text-[11px] text-[#8a8178]" data-testid="orch-empty">
          {t('orch.empty')}
        </p>
      )}
    </div>
  );
}
