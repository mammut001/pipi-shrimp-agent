/**
 * @jest-environment jsdom
 *
 * ChatInput wiring that ChatInput.layout.test.tsx cannot see: the terminal toggle (isTauri is read
 * when the module loads, so the Tauri marker is set before it is required) and the mode shown /
 * remembered while no chat exists yet.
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
  ExecutionModeDropdown: ({
    selectedModeId,
    onSelect,
  }: {
    selectedModeId: string;
    onSelect: (id: string) => void;
  }) =>
    require('react').createElement(
      'button',
      { 'data-testid': 'mode-stub', 'data-mode': selectedModeId, onClick: () => onSelect('ask') },
      selectedModeId,
    ),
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


// `isTauri` is evaluated at module load.
(window as unknown as Record<string, unknown>).__TAURI__ = {};
// eslint-disable-next-line @typescript-eslint/no-require-imports
const { ChatInput } = require('../ChatInput') as typeof import('../ChatInput');
import {
  peekPendingNewChatMode,
  setPendingNewChatMode,
} from '@/services/executionMode';
import { fireEvent } from '@testing-library/react';

const noSessionState = { ...defaultChatState, currentSessionId: null as string | null, sessions: [] as typeof defaultChatState.sessions };

describe('ChatInput terminal toggle', () => {
  beforeEach(() => {
    mockUseChatStore.setState({ ...defaultChatState });
    mockUseUIStore.setState({ ...defaultUIState });
    defaultUIState.toggleTerminalPanel.mockClear();
  });
  afterEach(() => cleanup());

  it('shows the toolbar terminal toggle in the desktop app and toggles the panel', () => {
    render(<ChatInput />);
    const toggle = screen.getByTestId('terminal-toggle-button');
    fireEvent.click(toggle);
    expect(defaultUIState.toggleTerminalPanel).toHaveBeenCalledTimes(1);
  });

  it('hides it while there is no session', () => {
    mockUseChatStore.setState(noSessionState);
    render(<ChatInput />);
    expect(screen.queryByTestId('terminal-toggle-button')).toBeNull();
  });
});

describe('ChatInput mode before and after a chat exists', () => {
  beforeEach(() => {
    mockUseChatStore.setState({ ...defaultChatState });
    mockUseUIStore.setState({ ...defaultUIState });
    defaultChatState.updateSessionExecutionMode.mockClear();
    setPendingNewChatMode(null);
  });
  afterEach(() => {
    cleanup();
    setPendingNewChatMode(null);
  });

  it('shows the new-chat default (Danger) when no chat exists', () => {
    mockUseChatStore.setState(noSessionState);
    render(<ChatInput />);
    expect(screen.getByTestId('mode-stub').getAttribute('data-mode')).toBe('danger');
  });

  it('remembers a mode picked before the first chat, instead of dropping the click', () => {
    mockUseChatStore.setState(noSessionState);
    render(<ChatInput />);
    fireEvent.click(screen.getByTestId('mode-stub')); // the stub picks Ask
    expect(peekPendingNewChatMode()).toBe('ask');
    expect(screen.getByTestId('mode-stub').getAttribute('data-mode')).toBe('ask');
    expect(defaultChatState.updateSessionExecutionMode).not.toHaveBeenCalled();
  });

  it('shows and edits the session mode once a chat exists, and drops a stale pending pick', () => {
    setPendingNewChatMode('ask');
    mockUseChatStore.setState({
      ...defaultChatState,
      sessions: [{ ...defaultChatState.sessions[0], executionMode: 'plan' }],
    });
    render(<ChatInput />);
    expect(screen.getByTestId('mode-stub').getAttribute('data-mode')).toBe('plan');
    fireEvent.click(screen.getByTestId('mode-stub'));
    expect(defaultChatState.updateSessionExecutionMode).toHaveBeenCalledWith('session-1', 'ask');
    // the pick was for the next chat; with a chat open it must not ambush a later new chat
    expect(peekPendingNewChatMode()).toBeNull();
  });
});
