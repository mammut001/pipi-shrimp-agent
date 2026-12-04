import { describe, expect, it, beforeEach, jest } from '@jest/globals';

describe('extrasStore', () => {
  beforeEach(() => {
    jest.resetModules();
    const mem = new Map<string, string>();
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      value: {
        getItem: (k: string) => mem.get(k) ?? null,
        setItem: (k: string, v: string) => void mem.set(k, v),
        removeItem: (k: string) => void mem.delete(k),
      },
    });
  });

  it('is off by default', async () => {
    const { useExtrasStore, isExtraEnabled } = await import('../extrasStore');
    expect(useExtrasStore.getState().extras).toEqual({ autoresearch: false, resume: false });
    expect(isExtraEnabled('resume')).toBe(false);
  });

  it('persists a toggle across reloads', async () => {
    const first = await import('../extrasStore');
    first.useExtrasStore.getState().setExtra('autoresearch', true);
    jest.resetModules();
    const second = await import('../extrasStore');
    expect(second.useExtrasStore.getState().extras).toEqual({ autoresearch: true, resume: false });
  });

  it('ignores corrupt stored data', async () => {
    localStorage.setItem('pipishrimp-extras', '{nope');
    const { useExtrasStore } = await import('../extrasStore');
    expect(useExtrasStore.getState().extras.autoresearch).toBe(false);
  });
});
