import { afterEach, describe, expect, it, jest } from '@jest/globals';

import {
  consumePendingNewChatMode,
  peekPendingNewChatMode,
  setPendingNewChatMode,
  subscribePendingNewChatMode,
} from '../index';

describe('pending new-chat mode', () => {
  afterEach(() => setPendingNewChatMode(null));

  it('is empty by default and consume takes it exactly once', () => {
    expect(peekPendingNewChatMode()).toBeNull();
    setPendingNewChatMode('ask');
    expect(peekPendingNewChatMode()).toBe('ask');
    expect(consumePendingNewChatMode()).toBe('ask');
    expect(peekPendingNewChatMode()).toBeNull();
    expect(consumePendingNewChatMode()).toBeNull();
  });

  it('notifies subscribers on real changes only and stops after unsubscribe', () => {
    const listener = jest.fn();
    const off = subscribePendingNewChatMode(listener);
    setPendingNewChatMode('plan');
    setPendingNewChatMode('plan'); // no change
    expect(listener).toHaveBeenCalledTimes(1);
    consumePendingNewChatMode();
    expect(listener).toHaveBeenCalledTimes(2);
    consumePendingNewChatMode(); // nothing to consume: silent
    expect(listener).toHaveBeenCalledTimes(2);
    off();
    setPendingNewChatMode('ask');
    expect(listener).toHaveBeenCalledTimes(2);
  });
});
