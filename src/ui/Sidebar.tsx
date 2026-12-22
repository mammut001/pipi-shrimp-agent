import { useMemo, useRef, useState } from 'react';

import type { SessionSummary } from '@/core/protocol';
import { age, folderName } from '@/lib/format';
import { deleteSession, openSession, pickFolderAndStart, renameSession, startDraft, useApp } from '@/store/app';

/** Sessions grouped by folder, newest folder first (the CLI's `/sessions all`). */
function groupByFolder(sessions: SessionSummary[]): Array<[string | null, SessionSummary[]]> {
  const groups = new Map<string | null, SessionSummary[]>();
  for (const s of sessions) {
    const key = s.projectFolder ?? null;
    groups.set(key, [...(groups.get(key) ?? []), s]);
  }
  return [...groups.entries()];
}

function SessionRow({ s, active }: { s: SessionSummary; active: boolean }) {
  const [editing, setEditing] = useState(false);
  const [title, setTitle] = useState(s.title ?? '');
  const [error, setError] = useState<string | null>(null);
  // Enter commits and Escape cancels; both then blur the input, which would commit again.
  const closing = useRef<null | 'commit' | 'cancel'>(null);
  const commit = () => {
    if (closing.current) return;
    closing.current = 'commit';
    setEditing(false);
    const t = title.trim();
    if (t && t !== s.title) {
      setError(null);
      void renameSession(s.sessionId, t).catch((err: unknown) => {
        setError(`Could not rename: ${err instanceof Error ? err.message : String(err)}`);
      });
    }
  };
  const cancel = () => {
    closing.current = 'cancel';
    setTitle(s.title ?? '');
    setError(null);
    setEditing(false);
  };
  const begin = () => {
    closing.current = null;
    setTitle(s.title ?? '');
    setError(null);
    setEditing(true);
  };
  return (
    <>
      <li
        className={`group flex items-center gap-1 rounded-md px-2 py-1 text-sm ${active ? 'bg-stone-200 text-stone-900' : 'text-stone-700 hover:bg-stone-100'}`}
        data-testid="session-row"
      >
        {editing ? (
          <input
            autoFocus
            value={title}
            aria-label="Session title"
            onChange={(e) => setTitle(e.target.value)}
            onBlur={() => commit()}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing || e.keyCode === 229) return;
              if (e.key === 'Enter') {
                e.preventDefault();
                commit();
              } else if (e.key === 'Escape') {
                e.preventDefault();
                cancel();
              }
            }}
            className="min-w-0 flex-1 rounded bg-white px-1 outline-none ring-1 ring-stone-300"
          />
        ) : (
          <button type="button" className="min-w-0 flex-1 truncate text-left" title={s.sessionId} onClick={() => void openSession(s.sessionId)}>
            {s.title || 'Untitled'}
          </button>
        )}
        <span className="shrink-0 text-[10px] text-stone-400 group-hover:hidden">{age(s.updatedAt)}</span>
        <span className="hidden shrink-0 gap-1 group-hover:flex">
          <button type="button" title="Rename" aria-label="Rename" className="px-0.5 text-stone-400 hover:text-stone-800" onClick={begin}>
            ✎
          </button>
          <button
            type="button"
            title="Delete"
            aria-label="Delete"
            className="px-0.5 text-stone-400 hover:text-red-600"
            onClick={() => void deleteSession(s.sessionId)}
          >
            ×
          </button>
        </span>
      </li>
      {error && (
        <li role="alert" className="px-2 pb-1 text-xs text-red-600" data-testid="rename-error">
          {error}
        </li>
      )}
    </>
  );
}

export function Sidebar() {
  const sessions = useApp((s) => s.sessions);
  const currentId = useApp((s) => s.currentId);
  const provider = useApp((s) => s.provider);
  const model = useApp((s) => s.model ?? s.provider?.model ?? null);
  const groups = useMemo(() => groupByFolder(sessions), [sessions]);
  return (
    <nav className="flex h-full w-64 shrink-0 flex-col border-r border-stone-200 bg-stone-50">
      <div className="flex items-center gap-2 px-3 py-3">
        <img src="/shrimp-avatar.png" alt="" className="h-6 w-6 rounded-full" />
        <span className="text-sm font-semibold text-stone-900">PiPi Shrimp</span>
      </div>
      <div className="px-3 pb-2">
        <button
          type="button"
          onClick={() => void pickFolderAndStart()}
          className="w-full rounded-md bg-stone-900 px-3 py-1.5 text-sm text-white hover:bg-stone-700"
        >
          New session…
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-2">
        {groups.length === 0 && <p className="px-2 py-4 text-xs text-stone-500">No sessions yet.</p>}
        {groups.map(([folder, list]) => (
          <section key={folder ?? '-'} className="mb-3">
            <div className="group flex items-center px-2 pb-0.5 pt-1">
              <span className="truncate text-[11px] font-semibold uppercase tracking-wide text-stone-500" title={folder ?? undefined}>
                {folderName(folder)}
              </span>
              {folder && (
                <button
                  type="button"
                  title={`New session in ${folder}`}
                  aria-label={`New session in ${folderName(folder)}`}
                  className="ml-auto hidden text-stone-400 hover:text-stone-900 group-hover:block"
                  onClick={() => startDraft(folder)}
                >
                  +
                </button>
              )}
            </div>
            <ul>
              {list.map((s) => (
                <SessionRow key={s.sessionId} s={s} active={s.sessionId === currentId} />
              ))}
            </ul>
          </section>
        ))}
      </div>
      <button
        type="button"
        onClick={() => useApp.setState({ settingsOpen: true })}
        className="flex items-center gap-2 border-t border-stone-200 px-3 py-2 text-left text-xs text-stone-600 hover:bg-stone-100"
      >
        <span className="min-w-0 flex-1 truncate">
          {provider ? `${provider.id} · ${model ?? 'default model'}` : 'No provider'}
        </span>
        <span aria-hidden>⚙</span>
        <span className="sr-only">Settings</span>
      </button>
    </nav>
  );
}
