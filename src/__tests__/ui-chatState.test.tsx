/** @jest-environment jsdom */
/** What belongs to one chat stays with it, and Escape closes Settings as soon as it is open. */
import { act, createElement, type FunctionComponent } from 'react';
import { createRoot } from 'react-dom/client';

import { newChat, type Block } from '@/lib/transcript';
import { useApp } from '@/store/app';
import { Chat } from '@/ui/Chat';
import { Settings } from '@/ui/Settings';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function mount(component: FunctionComponent) {
  const div = document.body.appendChild(document.createElement('div'));
  const root = createRoot(div);
  act(() => root.render(createElement(component)));
  return { div, unmount: () => act(() => root.unmount()) };
}

it('an expanded block of one session is not expanded in another', () => {
  const tool: Block = { kind: 'tool', id: 'c1', name: 'bash', args: '{}', result: 'ok', isError: false, images: [] };
  useApp.setState({ currentId: 'a', chats: { a: newChat('a', [tool]), b: newChat('b', [tool]) } });
  const { div, unmount } = mount(Chat);
  div.querySelector('details')!.open = true;
  act(() => useApp.setState({ currentId: 'b' }));
  expect(div.querySelector('details')!.open).toBe(false);
  unmount();
});

it('Escape closes Settings without anything in it being focused', () => {
  useApp.setState({ settingsOpen: true, provider: null });
  const { unmount } = mount(Settings);
  const press = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
  act(() => void document.body.dispatchEvent(press));
  expect(useApp.getState().settingsOpen).toBe(false);
  expect(press.defaultPrevented).toBe(true);
  unmount();
});
