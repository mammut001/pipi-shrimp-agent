/** @jest-environment jsdom */
import { act, createElement } from 'react';
import { createRoot } from 'react-dom/client';

import { newChat } from '@/lib/transcript';
import { useApp } from '@/store/app';
import { Composer } from '@/ui/Composer';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

it('text handed back appears in the input once', () => {
  const div = document.body.appendChild(document.createElement('div'));
  const root = createRoot(div);
  useApp.setState({ currentId: 's1', chats: { s1: newChat('s1') } });
  act(() => root.render(createElement(Composer, { busy: false, onSubmit: () => {}, onStop: () => {} })));
  act(() => useApp.setState({ chats: { s1: { ...newChat('s1'), returned: 'my long prompt' } } }));
  expect(div.querySelector('textarea')!.value).toBe('my long prompt');
  expect(useApp.getState().chats.s1.returned).toBeNull();
  act(() => root.unmount());
});
