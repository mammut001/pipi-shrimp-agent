/** @jest-environment jsdom */
import { shouldUseCliCore, CLI_CORE_LOCAL_STORAGE_KEY } from '../cliCoreSeam';

describe('shouldUseCliCore default', () => {
  const w = window as unknown as Record<string, unknown>;
  afterEach(() => {
    delete w.__TAURI_INTERNALS__;
    localStorage.removeItem(CLI_CORE_LOCAL_STORAGE_KEY);
    delete process.env.PIPISHRIMP_USE_CLI_CORE;
  });

  it('is on inside the Tauri desktop app', () => {
    w.__TAURI_INTERNALS__ = {};
    expect(shouldUseCliCore()).toBe(true);
  });

  it('is off outside Tauri (browser/jest has no sidecar)', () => {
    expect(shouldUseCliCore()).toBe(false);
  });

  it('can be switched off via localStorage escape hatch inside Tauri', () => {
    w.__TAURI_INTERNALS__ = {};
    localStorage.setItem(CLI_CORE_LOCAL_STORAGE_KEY, '0');
    expect(shouldUseCliCore()).toBe(false);
  });
});
