/**
 * A mode picked in the composer before any chat existed applies to the next chat created by
 * startSession (once); otherwise new chats get the default (Danger).
 */
import { beforeEach, describe, expect, it, jest } from '@jest/globals';

const mockInvoke = jest.fn<(...args: unknown[]) => Promise<unknown>>();

jest.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));
jest.mock('@tauri-apps/api/event', () => ({
  listen: jest.fn(async () => jest.fn()),
}));

import { useChatStore } from '../index';
import { setPendingNewChatMode, peekPendingNewChatMode } from '../../../services/executionMode';

describe('startSession and the pending new-chat mode', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    mockInvoke.mockResolvedValue(undefined);
    setPendingNewChatMode(null);
    useChatStore.setState({
      sessions: [],
      projects: [],
      currentSessionId: null,
      isStreaming: false,
      isInitialized: true,
      streamingContent: '',
      streamingReasoning: '',
      error: null,
      streamingTimeoutId: null,
      lastUiUpdateTime: 0,
      pendingToolCalls: 0,
      pendingToolResults: [],
      streamingSessionId: null,
    });
  });

  const currentMode = () => {
    const state = useChatStore.getState();
    return state.sessions.find((s) => s.id === state.currentSessionId)?.executionMode;
  };

  it('without a pending pick a new chat is Danger (the default)', async () => {
    await useChatStore.getState().startSession();
    expect(currentMode()).toBe('danger');
  });

  it('applies the pending pick to exactly one new chat', async () => {
    setPendingNewChatMode('ask');
    await useChatStore.getState().startSession();
    expect(currentMode()).toBe('ask');
    expect(peekPendingNewChatMode()).toBeNull();
    await useChatStore.getState().startSession();
    expect(currentMode()).toBe('danger');
  });
});
