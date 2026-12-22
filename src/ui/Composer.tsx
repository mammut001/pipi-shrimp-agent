import { useEffect, useMemo, useState } from 'react';

import { completions, pluginCommandDefs } from '@/lib/commands';
import { currentChat, takeReturned, useApp } from '@/store/app';

/**
 * The input line. Enter sends, Shift+Enter is a newline. A leading `/` opens the command list
 * (Up/Down choose, Tab completes, Esc closes), like the CLI.
 */
export function Composer({
  busy,
  disabled = false,
  onSubmit,
  onStop,
}: {
  busy: boolean;
  disabled?: boolean;
  onSubmit: (text: string) => void;
  onStop: () => void;
}) {
  const [text, setText] = useState('');
  const [active, setActive] = useState(0);
  const [dismissed, setDismissed] = useState(false);
  const plugins = useApp((s) => s.pluginCommands);
  const extra = useMemo(() => pluginCommandDefs(plugins), [plugins]);
  const items = useMemo(() => (dismissed ? [] : completions(text, extra)), [text, dismissed, extra]);

  const returned = useApp((s) => currentChat(s)?.returned ?? null);
  useEffect(() => {
    const back = takeReturned();
    if (back !== null) setText((typed) => (typed ? `${back}\n\n${typed}` : back));
  }, [returned]);

  const complete = (i: number) => {
    const c = items[i];
    if (c) setText(`/${c.name}${c.hint ? ' ' : ''}`);
  };
  const send = () => {
    if (disabled || !text.trim()) return;
    onSubmit(text);
    setText('');
  };

  return (
    <div className="relative mx-auto w-full max-w-3xl px-6 pb-2">
      {items.length > 0 && (
        <ul className="absolute bottom-full left-6 right-6 mb-1 max-h-64 overflow-y-auto rounded-lg border border-stone-200 bg-white py-1 text-sm shadow-lg" role="listbox">
          {items.map((c, i) => (
            <li
              key={c.name}
              role="option"
              aria-selected={i === active}
              onMouseDown={(e) => {
                e.preventDefault();
                complete(i);
              }}
              className={`flex cursor-pointer gap-3 px-3 py-1 ${i === active ? 'bg-stone-100' : ''}`}
            >
              <span className="font-mono text-stone-900">
                /{c.name}
                {c.hint && <span className="text-stone-400"> {c.hint}</span>}
              </span>
              <span className="truncate text-stone-500">{c.desc}</span>
            </li>
          ))}
        </ul>
      )}
      <div className="flex items-end gap-2 rounded-xl border border-stone-300 bg-white px-3 py-2 shadow-sm focus-within:border-stone-500">
        <textarea
          value={text}
          rows={Math.min(8, text.split('\n').length)}
          placeholder={disabled ? 'Loading session…' : 'Message, or / for commands'}
          aria-label="Message"
          aria-busy={disabled || undefined}
          className="max-h-48 flex-1 resize-none bg-transparent text-sm outline-none"
          onChange={(e) => {
            setText(e.target.value);
            setActive(0);
            setDismissed(false);
          }}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (items.length > 0) {
              if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                e.preventDefault();
                const d = e.key === 'ArrowDown' ? 1 : -1;
                setActive((a) => (a + d + items.length) % items.length);
                return;
              }
              if (e.key === 'Tab') {
                e.preventDefault();
                complete(active);
                return;
              }
              if (e.key === 'Escape') {
                e.preventDefault();
                setDismissed(true);
                return;
              }
              if (e.key === 'Enter' && !e.shiftKey && items[active] && text.trim() !== `/${items[active].name}`) {
                e.preventDefault();
                complete(active);
                return;
              }
            }
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              send();
            }
          }}
        />
        {busy ? (
          <button type="button" onClick={onStop} className="rounded-lg bg-stone-200 px-3 py-1 text-sm text-stone-800 hover:bg-stone-300">
            Stop
          </button>
        ) : (
          <button
            type="button"
            onClick={send}
            disabled={disabled || !text.trim()}
            className="rounded-lg bg-stone-900 px-3 py-1 text-sm text-white disabled:opacity-30"
          >
            Send
          </button>
        )}
      </div>
    </div>
  );
}
