/**
 * @jest-environment jsdom
 */

import React from 'react';
import { afterEach, beforeEach, describe, expect, it, jest } from '@jest/globals';
import { cleanup, render, screen } from '@testing-library/react';
import { create } from 'zustand';

type SelectorHook<T> = {
  (): T;
  <U>(selector: (state: T) => U): U;
  getState: () => T;
  setState: (partial: Partial<T> | ((state: T) => Partial<T>), replace?: boolean) => void;
};

function createMockHook<T extends Record<string, unknown>>(
  initializer: Parameters<typeof create<T>>[0],
): SelectorHook<T> {
  const store = create<T>(initializer);
  const hook = ((selector?: (state: T) => unknown) => (
    selector ? store(selector) : store()
  )) as SelectorHook<T>;
  hook.getState = store.getState;
  hook.setState = store.setState;
  return hook;
}

const defaultChatState = {
  isStreaming: false,
  pendingToolCalls: 0,
  pendingToolResults: [] as Array<{ id: string; result?: unknown }>,
  sendMessage: jest.fn(),
  stopGeneration: jest.fn(),
  currentSessionId: 'session-1',
  sessions: [
    {
      id: 'session-1',
      permissionMode: 'standard',
      executionMode: 'ask',
      workDir: '/tmp/workspace',
      projectDir: null,
      pipiOutputDir: null,
      messages: [],
    },
  ],
  setSessionProjectDir: jest.fn(),
  setSessionPipiOutputDir: jest.fn(),
  clearSessionProjectDir: jest.fn(),
  clearSessionPipiOutputDir: jest.fn(),
  updateSessionExecutionMode: jest.fn(),
};

const mockUseChatStore = createMockHook(() => ({ ...defaultChatState }));

const defaultUIState = {
  toggleSettings: jest.fn(),
  addNotification: jest.fn(),
  toggleTerminalPanel: jest.fn(),
  terminalPanelVisible: false,
};

const mockUseUIStore = createMockHook(() => ({ ...defaultUIState }));

const defaultMCPState = {
  setDropdownOpen: jest.fn(),
};

const mockUseMCPStore = createMockHook(() => ({ ...defaultMCPState }));

const defaultSessionGoalState = {
  goalsBySession: {} as Record<string, { objective?: string }>,
  hydrate: jest.fn(),
  bindSession: jest.fn(),
  setObjective: jest.fn(),
  clearGoal: jest.fn(),
};

const mockUseSessionGoalStore = createMockHook(() => ({ ...defaultSessionGoalState }));

const mockInvoke = jest.fn().mockResolvedValue(undefined);

jest.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

jest.mock('@/utils/safeInvoke', () => ({
  safeInvoke: jest.fn(),
  safeInvokeOrNull: jest.fn(),
}));

jest.mock('@/store', () => ({
  useChatStore: mockUseChatStore,
  useUIStore: mockUseUIStore,
}));

jest.mock('@/store/mcpStore', () => ({
  useMCPStore: mockUseMCPStore,
}));

jest.mock('@/store/sessionGoalStore', () => ({
  useSessionGoalStore: mockUseSessionGoalStore,
}));

jest.mock('@/components/mcp', () => ({
  MCPChatButton: () => null,
  MCPDropdown: () => null,
}));

jest.mock('../BrowserIntentConfirm', () => ({
  BrowserIntentConfirm: () => null,
}));

jest.mock('../chatInput/ExecutionModeDropdown', () => ({
  ExecutionModeDropdown: () => null,
  BypassWarningDialog: () => null,
}));

jest.mock('../chatInput/ExecutionModeDropdownErrorBoundary', () => ({
  ExecutionModeDropdownErrorBoundary: ({ children }: { children?: React.ReactNode }) => children ?? null,
}));

jest.mock('../chatInput/SessionFolderChip', () => ({
  SessionFolderChip: () => null,
}));

jest.mock('../chatInput/BlockComposer', () => ({
  BlockComposer: () => null,
}));

import { ChatInput } from '../ChatInput';

describe('ChatInput composer layout (narrow workspace column regression)', () => {
  beforeEach(() => {
    mockUseChatStore.setState({ ...defaultChatState });
    mockUseUIStore.setState({ ...defaultUIState });
    mockUseMCPStore.setState({ ...defaultMCPState });
    mockUseSessionGoalStore.setState({ ...defaultSessionGoalState });
  });

  afterEach(() => {
    cleanup();
  });

  it.each(['default', 'compact'] as const)(
    'stacks the textarea on its own full-width row above the toolbar (%s density)',
    (density) => {
      render(<ChatInput density={density} />);

      const textarea = screen.getByPlaceholderText('chat.inputPlaceholder');
      const toolbar = screen.getByTestId('composer-action-toolbar');

      // jsdom does no layout: pin the classes that make the field always visible.
      const row = textarea.parentElement as HTMLElement;
      expect(row.classList.contains('flex-col')).toBe(true);
      expect(row.classList.contains('items-end')).toBe(false);
      expect(textarea.classList.contains('w-full')).toBe(true);
      expect(textarea.classList.contains('min-w-0')).toBe(true);
      expect(textarea.classList.contains('flex-1')).toBe(false);

      // Toolbar is the textarea's following sibling in the same column.
      expect(toolbar.parentElement).toBe(row);
      expect(
        textarea.compareDocumentPosition(toolbar) & Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
    },
  );

  it('pins the send control to the right edge of the toolbar', () => {
    render(<ChatInput />);
    expect(screen.getByTestId('composer-send-control').classList.contains('ml-auto')).toBe(true);
  });
});
