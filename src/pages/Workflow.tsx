/**
 * Workflow Page - Entry point for the workflow system
 *
 * Wraps WorkflowView in MainLayout for consistent app layout (Sidebar + content area).
 */

import { MainLayout } from '@/layout';
import { useWorkflowStore } from '@/store';
import { WorkflowView, FilePreviewPanel } from '@/components/workflow';

export function Workflow() {
  // The preview panel opens when there is a file to preview; otherwise it stays out of the way
  // (the edge handle still opens it).
  const hasPreviewFile = useWorkflowStore((s) => Boolean(s.selectedPreviewFile));
  return (
    <MainLayout
      showRightPanel={hasPreviewFile ? true : undefined}
      rightPanelContent={<FilePreviewPanel />}
      rightPanelWidthClassName="w-[360px] min-w-[320px] max-w-[420px]"
    >
      <WorkflowView />
    </MainLayout>
  );
}

export default Workflow;
