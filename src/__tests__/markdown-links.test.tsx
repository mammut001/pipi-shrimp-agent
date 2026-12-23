/** @jest-environment jsdom */
import { invoke } from '@tauri-apps/api/core';
import { act, createElement } from 'react';
import { createRoot } from 'react-dom/client';

import { Markdown } from '@/ui/Markdown';

// The global mock renders plain text: this one renders one link through the component's `a`.
jest.mock('react-markdown', () => ({
  __esModule: true,
  default: ({ children, components }: any) => components.a({ href: children, children: 'link' }),
}));

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

async function click(href: string): Promise<boolean> {
  const div = document.body.appendChild(document.createElement('div'));
  const root = createRoot(div);
  act(() => root.render(createElement(Markdown, { text: href })));
  const event = new MouseEvent('click', { bubbles: true, cancelable: true });
  await act(async () => {
    div.querySelector('a')!.dispatchEvent(event);
    for (let i = 0; i < 5; i++) await new Promise((r) => setTimeout(r, 0));
  });
  act(() => root.unmount());
  return event.defaultPrevented;
}

it('inside Tauri a link opens in the system browser; elsewhere it stays a normal link', async () => {
  expect(await click('https://example.com/a')).toBe(false);
  expect(invoke).not.toHaveBeenCalled();
  (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  expect(await click('https://example.com/a')).toBe(true);
  expect(invoke).toHaveBeenCalledWith('open_url', { url: 'https://example.com/a' });
});
