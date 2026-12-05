import React from 'react';
import { SessionFolderChip } from './SessionFolderChip';

export interface SessionFolderBarProps {
  /** The currently active session, or null if no session is open */
  currentSession: { id: string } | null;
  /** Current project directory path, if bound */
  projectDir?: string | null;
  /** Current PiPi output directory path, if bound */
  pipiOutputDir?: string | null;
  /** Which folder kind is currently performing a bind/clear operation, if any */
  isBindingFolder?: 'project' | 'output' | null;
  /** Explicit binding state for the project folder */
  isBindingProject?: boolean;
  /** Explicit binding state for the output folder */
  isBindingOutput?: boolean;
  /** Callback to bind or change the project directory */
  onBindProject: () => void | Promise<void | string | null | undefined>;
  /** Callback to clear the project directory */
  onClearProject: () => void | Promise<void | string | null | undefined>;
  /** Callback to bind or change the PiPi output directory */
  onBindOutput: () => void | Promise<void | string | null | undefined>;
  /** Callback to clear the PiPi output directory */
  onClearOutput: () => void | Promise<void | string | null | undefined>;
}

/**
 * SessionFolderBar - renders the two-folder chips (Project and PiPi Output)
 * when a session is active. The terminal toggle lives in ComposerActionToolbar.
 */
export function SessionFolderBar({
  currentSession,
  projectDir,
  pipiOutputDir,
  isBindingFolder,
  isBindingProject,
  isBindingOutput,
  onBindProject,
  onClearProject,
  onBindOutput,
  onClearOutput,
}: SessionFolderBarProps) {
  if (!currentSession) {
    return null;
  }

  const projectBinding = isBindingProject ?? (isBindingFolder === 'project');
  const outputBinding = isBindingOutput ?? (isBindingFolder === 'output');

  return (
    <div className="px-4 pt-3 pb-1 flex items-center gap-2 flex-wrap" data-testid="session-folder-bar">
      <SessionFolderChip
        kind="project"
        value={projectDir ?? null}
        isBinding={projectBinding}
        onBind={onBindProject}
        onClear={onClearProject}
      />
      {/* The output folder defaults to a managed location: show it only when the user set one. */}
      {(pipiOutputDir || outputBinding) && (
        <SessionFolderChip
          kind="output"
          value={pipiOutputDir ?? null}
          isBinding={outputBinding}
          onBind={onBindOutput}
          onClear={onClearOutput}
        />
      )}
    </div>
  );
}
