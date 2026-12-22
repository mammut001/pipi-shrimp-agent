/** @jest-environment jsdom */
/**
 * Enter commits once even when blur follows (unmount blurs the field).
 * Escape cancels, including the blur that follows. A plain blur commits once.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';

import type { Host } from '@/core/host';
import { boot, useApp } from '@/store/app';
import { Sidebar } from '@/ui/Sidebar';
import { FakeTransport } from './fakeTransport';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const session = {
  sessionId: 's1',
  title: 'Old title',
  createdAt: 1,
  updatedAt: 1,
  projectFolder: '/work/app',
  model: null,
};

const transport = new FakeTransport();
transport.handlers['session.list'] = () => ({ sessions: [session] });
transport.handlers['session.rename'] = () => ({});
transport.handlers['config.get'] = () => ({ key: 'orchestrator', value: { enabled: false } });

const host: Host = {
  transport,
  async cli(args) {
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: 'openai', style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: {} }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') return { ok: true, stdout: '[]', stderr: '' };
    return { ok: true, stdout: '', stderr: '' };
  },
  pickFolder: async () => null,
  confirm: async () => false,
  installPlugin: async () => ({ installed: false, message: '' }),
};

const roots: Root[] = [];
afterEach(() => {
  act(() => roots.splice(0).forEach((r) => r.unmount()));
  document.body.innerHTML = '';
  transport.calls.length = 0;
});

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await act(async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });
  if (useApp.getState().sessions.length === 0) {
    throw new Error(`sidebar boot failed: ${useApp.getState().error ?? useApp.getState().phase}`);
  }
});

function render(): HTMLElement {
  const el = document.createElement('div');
  document.body.appendChild(el);
  const root = createRoot(el);
  roots.push(root);
  act(() => root.render(<Sidebar />));
  return el;
}

function openRename(el: HTMLElement): HTMLInputElement {
  const btn = el.querySelector('[aria-label="Rename"]') as HTMLButtonElement | null;
  if (!btn) throw new Error('rename button missing');
  act(() => btn.click());
  const input = el.querySelector('input[aria-label="Session title"]') as HTMLInputElement | null;
  if (!input) throw new Error('rename input missing');
  return input;
}

function typeTitle(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')?.set;
  if (!setter) throw new Error('input value setter missing');
  setter.call(input, value);
  act(() => input.dispatchEvent(new Event('input', { bubbles: true })));
}

/**
 * Key, then the blur that follows it. Both run before `act` flushes, so the input
 * is still mounted and the blur handler still sees the key (Enter or Escape).
 */
async function keyThenBlur(input: HTMLInputElement, key: string) {
  let blurredWhileMounted = false;
  act(() => {
    input.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
    if (!input.isConnected) return;
    blurredWhileMounted = true;
    input.dispatchEvent(new FocusEvent('focusout', { bubbles: true }));
  });
  expect(blurredWhileMounted).toBe(true);
  await act(async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });
}

async function blurInput(input: HTMLInputElement) {
  act(() => input.dispatchEvent(new FocusEvent('focusout', { bubbles: true })));
  await act(async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });
}

const renames = () => transport.callsOf('session.rename').map((c) => c.params);

describe('sidebar rename', () => {
  it('Enter commits once when blur follows', async () => {
    const el = render();
    const input = openRename(el);
    typeTitle(input, '  New title  ');
    await keyThenBlur(input, 'Enter');
    expect(renames()).toEqual([{ sessionId: 's1', title: 'New title' }]);
  });

  it('Escape cancels, and a later blur commits once', async () => {
    const el = render();
    const input = openRename(el);
    typeTitle(input, 'Nope');
    await keyThenBlur(input, 'Escape');
    expect(renames()).toEqual([]);
    const again = openRename(el);
    expect(again.value).toBe('Old title');
    typeTitle(again, 'Saved');
    await blurInput(again);
    expect(renames()).toEqual([{ sessionId: 's1', title: 'Saved' }]);
  });

  it('Enter and Escape during IME composition do not commit or cancel', async () => {
    const el = render();
    const input = openRename(el);
    typeTitle(input, '中文');
    act(() => {
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', isComposing: true, bubbles: true }));
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', isComposing: true, bubbles: true }));
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', keyCode: 229, bubbles: true }));
      input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', keyCode: 229, bubbles: true }));
    });
    expect(renames()).toEqual([]);
    expect(el.querySelector('input[aria-label="Session title"]')).toBe(input);
    expect(input.value).toBe('中文');
    await keyThenBlur(input, 'Enter');
    expect(renames()).toEqual([{ sessionId: 's1', title: '中文' }]);
  });
});
