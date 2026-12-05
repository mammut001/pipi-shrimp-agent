import { useState } from 'react';
import { t } from '@/i18n';
import { useResponsiveLayout } from '@/hooks/useResponsiveLayout';
import { OrchestratorSection } from './OrchestratorPanel';
import { useOrchestratorView } from './useOrchestratorView';

/** Tiny status chip for the chat footer; the caller opens the right panel on the main tab. Hidden when the section is hidden. */
export function OrchestratorChip({ chatSessionId, onOpen }: { chatSessionId: string; onOpen: () => void }) {
  const { visible, running } = useOrchestratorView(chatSessionId);
  const { forceHideRightPanel } = useResponsiveLayout();
  const [inlineOpen, setInlineOpen] = useState(false);
  if (!visible) return null;
  // Below 1180px the right panel cannot render, so the chip expands the section inline instead.
  const inline = forceHideRightPanel;
  return (
    <div className="flex flex-col items-center px-4 pb-1">
      <button
        type="button"
        onClick={inline ? () => setInlineOpen((v) => !v) : onOpen}
        aria-expanded={inline ? inlineOpen : undefined}
        title={t('orch.chip.open')}
        data-testid="orch-chip"
        className="rounded-full bg-indigo-50 px-2 py-0.5 text-[11px] font-medium tabular-nums text-indigo-700 ring-1 ring-indigo-200 hover:bg-indigo-100"
      >
        {running > 0 ? t('orch.chip.running', { n: running }) : t('orch.chip.idle')}
      </button>
      {inline && inlineOpen && (
        <div className="mt-1 max-h-[50vh] w-full max-w-[560px] overflow-y-auto" data-testid="orch-chip-inline">
          <OrchestratorSection chatSessionId={chatSessionId} />
        </div>
      )}
    </div>
  );
}
