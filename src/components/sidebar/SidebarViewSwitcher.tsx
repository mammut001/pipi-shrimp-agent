import React, { type Dispatch, type SetStateAction } from 'react';
import { t } from '@/i18n';
import type { useUIStore } from '@/store';

type CurrentView = ReturnType<typeof useUIStore.getState>['currentView'];
type SetCurrentView = ReturnType<typeof useUIStore.getState>['setCurrentView'];

interface SidebarViewSwitcherProps {
  currentView: CurrentView;
  setCurrentView: SetCurrentView;
  sessionCount: number;
  workflowCount: number;
  isMultiSelectMode: boolean;
  setIsMultiSelectMode: Dispatch<SetStateAction<boolean>>;
  setSelectedSessions: Dispatch<SetStateAction<Set<string>>>;
  isWorkflowMultiSelectMode: boolean;
  setIsWorkflowMultiSelectMode: Dispatch<SetStateAction<boolean>>;
  setSelectedWorkflows: Dispatch<SetStateAction<Set<string>>>;
}

export function SidebarViewSwitcher({
  currentView,
  setCurrentView,
  sessionCount,
  workflowCount,
  isMultiSelectMode,
  setIsMultiSelectMode,
  setSelectedSessions,
  isWorkflowMultiSelectMode,
  setIsWorkflowMultiSelectMode,
  setSelectedWorkflows,
}: SidebarViewSwitcherProps) {
  const isWorkflowView = currentView === 'workflow';
  const selecting = isWorkflowView ? isWorkflowMultiSelectMode : isMultiSelectMode;
  const itemCount = isWorkflowView ? workflowCount : sessionCount;

  const toggleMultiSelect = () => {
    // An empty list cannot be entered into selection mode, but it must still be possible to leave it.
    if (itemCount === 0 && !selecting) return;
    if (isWorkflowView) {
      setIsWorkflowMultiSelectMode(!isWorkflowMultiSelectMode);
      if (isWorkflowMultiSelectMode) setSelectedWorkflows(new Set());
    } else {
      setIsMultiSelectMode(!isMultiSelectMode);
      if (isMultiSelectMode) setSelectedSessions(new Set());
    }
  };

  return (
    <>
        {/* View Toggle - Modern Pill Style with Better Spacing */}
        <div className="flex items-center gap-2 p-1 bg-gray-100 rounded-xl mt-2 mb-1">
          <button
            onClick={() => setCurrentView('chat')}
            className={`flex-1 py-2 rounded-lg font-medium text-sm transition-all duration-200 ${currentView === 'chat'
                ? 'bg-white text-gray-900 shadow-sm'
                : 'text-gray-600 hover:text-gray-900'
              }`}
          >
            {t('nav.chat')}
          </button>
          <button
            onClick={() => setCurrentView('workflow')}
            className={`flex-1 py-2 rounded-lg font-medium text-sm transition-all duration-200 ${currentView === 'workflow'
                ? 'bg-white text-gray-900 shadow-sm'
                : 'text-gray-600 hover:text-gray-900'
              }`}
          >
            {t('nav.workflow')}
          </button>
        </div>

        {/* Multi-select toggle: a ghost button under the pill, so it does not read as a third tab */}
        {(currentView === 'chat' || currentView === 'workflow') && (
          <div className="flex justify-end mb-3">
            <button
              onClick={toggleMultiSelect}
              disabled={itemCount === 0 && !selecting}
              aria-pressed={selecting}
              className={`flex items-center gap-1 px-1 py-0.5 text-xs transition-colors disabled:opacity-40 disabled:cursor-not-allowed ${selecting
                  ? 'text-blue-700'
                  : 'text-gray-500 hover:text-gray-900'
                }`}
              title={selecting ? t('sidebar.exitSelection') : t('sidebar.select')}
            >
              {selecting ? (
                <>
                  <svg className="w-3.5 h-3.5" fill="currentColor" viewBox="0 0 20 20">
                    <path fillRule="evenodd" d="M16.707 5.293a1 1 0 010 1.414l-8 8a1 1 0 01-1.414 0l-4-4a1 1 0 011.414-1.414L8 12.586l7.293-7.293a1 1 0 011.414 0z" clipRule="evenodd" />
                  </svg>
                  {t('sidebar.selecting')}
                </>
              ) : (
                t('sidebar.select')
              )}
            </button>
          </div>
        )}
    </>
  );
}
