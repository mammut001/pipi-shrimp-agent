/**
 * @jest-environment jsdom
 *
 * refreshCliProvider: what the store ends up holding, request sharing, and the focus throttle that
 * keeps a denied keychain prompt from re-opening every time the window regains focus.
 */
import { afterEach, beforeEach, describe, expect, it, jest } from '@jest/globals';

// Only `cli_provider_config` is scripted: the settings store invokes other commands (secrets) at
// start-up, which must neither consume scripted answers nor be counted.
const mockInvoke = jest.fn<(cmd: string) => Promise<unknown>>();
jest.mock('@tauri-apps/api/core', () => ({
  invoke: (cmd: string) => (cmd === 'cli_provider_config' ? mockInvoke(cmd) : Promise.resolve(null)),
}));

const GOOD = {
  ok: true,
  provider: { id: 'anthropic', style: 'anthropic', model: 'claude-x', apiKey: 'k', name: 'Anthropic' },
};

async function load() {
  jest.resetModules();
  const provider = await import('../cliProvider');
  const { useSettingsStore } = await import('@/store/settingsStore');
  return { ...provider, store: useSettingsStore };
}

describe('refreshCliProvider', () => {
  beforeEach(() => {
    mockInvoke.mockReset();
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  });
  afterEach(() => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  });

  it('stores the CLI provider as an app config on success', async () => {
    mockInvoke.mockResolvedValue(GOOD);
    const { refreshCliProvider, store } = await load();
    await refreshCliProvider();
    expect(mockInvoke).toHaveBeenCalledWith('cli_provider_config');
    const s = store.getState();
    expect(s.cliConfigError).toBeNull();
    expect(s.cliConfig).toMatchObject({ id: 'pipishrimp-cli', model: 'claude-x', apiFormat: 'anthropic' });
  });

  it('explains an unconfigured CLI instead of leaving the old config', async () => {
    mockInvoke.mockResolvedValueOnce(GOOD).mockResolvedValueOnce({ ok: false, error: 'no key saved' });
    const { refreshCliProvider, store } = await load();
    await refreshCliProvider();
    await refreshCliProvider();
    expect(store.getState().cliConfig).toBeNull();
    expect(store.getState().cliConfigError).toBe('no key saved');
  });

  it('flags an incomplete export and a thrown error', async () => {
    mockInvoke.mockResolvedValueOnce({ ok: true, provider: { id: 'anthropic', model: 'm' } });
    const { refreshCliProvider, store } = await load();
    await refreshCliProvider();
    expect(store.getState().cliConfig).toBeNull();
    expect(store.getState().cliConfigError).toContain('pipishrimp login');

    mockInvoke.mockRejectedValueOnce(new Error('spawn failed'));
    await refreshCliProvider();
    expect(store.getState().cliConfigError).toBe('spawn failed');
  });

  it('concurrent refreshes share one read', async () => {
    let release!: (v: unknown) => void;
    mockInvoke.mockReturnValue(new Promise((r) => (release = r)));
    const { refreshCliProvider } = await load();
    const a = refreshCliProvider();
    const b = refreshCliProvider();
    release(GOOD);
    await Promise.all([a, b]);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
  });

  it('a focus refresh is skipped after a failure and within the throttle window', async () => {
    mockInvoke.mockResolvedValueOnce({ ok: false, error: 'denied' });
    const { refreshCliProvider, refreshCliProviderOnFocus, FOCUS_REFRESH_MIN_MS } = await load();
    await refreshCliProvider();
    mockInvoke.mockClear();
    await refreshCliProviderOnFocus(Date.now() + 10 * FOCUS_REFRESH_MIN_MS);
    expect(mockInvoke).not.toHaveBeenCalled();

    // a success restarts the throttle clock
    mockInvoke.mockResolvedValue(GOOD);
    await refreshCliProvider();
    mockInvoke.mockClear();
    await refreshCliProviderOnFocus(Date.now() + 1000);
    expect(mockInvoke).not.toHaveBeenCalled();
    await refreshCliProviderOnFocus(Date.now() + FOCUS_REFRESH_MIN_MS + 1000);
    expect(mockInvoke).toHaveBeenCalledTimes(1);
  });

  it('does nothing outside the Tauri webview', async () => {
    delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
    const { refreshCliProvider } = await load();
    await refreshCliProvider();
    expect(mockInvoke).not.toHaveBeenCalled();
  });
});
