import { sessionGrantLabel, shortToolName, toolSummary, formatTokens, formatUsd, truncate } from '@/lib/format';
import { estimateCost, priceOf } from '@/lib/pricing';
import type { Chat as ChatState, PendingPermission } from '@/lib/transcript';
import { cancel, currentChat, currentSession, respondPermission, submit, takeBack, useApp } from '@/store/app';
import { useOrchestratorStore } from '@/store/orchestrator';
import { Composer } from './Composer';
import { Transcript } from './Transcript';

function PermissionCard({ p }: { p: PendingPermission & { worker?: string } }) {
  const btn = 'rounded-md px-3 py-1 text-sm ring-1';
  return (
    <div className="mx-auto mb-2 w-full max-w-3xl px-6" data-testid="permission-card">
      <div className={`rounded-xl border px-3 py-2 ${p.destructive ? 'border-red-300 bg-red-50' : 'border-amber-300 bg-amber-50'}`}>
        {p.worker && (
          <p className="mb-0.5 text-xs font-medium text-stone-600" data-testid="permission-worker">
            Worker: {p.worker}
          </p>
        )}
        <p className="text-sm font-medium text-stone-900">
          {p.destructive ? `⚠ destructive: ${p.destructive}` : `Allow ${shortToolName(p.tool.name)}? (risk: ${p.risk})`}
        </p>
        <pre className="mt-1 max-h-32 overflow-auto whitespace-pre-wrap font-mono text-xs text-stone-700">
          {truncate(toolSummary(p.tool.name, p.tool.arguments), 600)}
        </pre>
        <div className="mt-2 flex gap-2">
          <button type="button" className={`${btn} bg-stone-900 text-white ring-stone-900`} onClick={() => void respondPermission('allow_once')}>
            Allow once
          </button>
          {!p.destructive && (
            <button type="button" className={`${btn} bg-white ring-stone-300`} onClick={() => void respondPermission('allow_session')}>
              {sessionGrantLabel(p.scope)}
            </button>
          )}
          <button type="button" className={`${btn} bg-white ring-stone-300`} onClick={() => void respondPermission('deny')}>
            Deny
          </button>
        </div>
      </div>
    </div>
  );
}

/** The CLI's status line: model, tokens (cached share), estimated cost, goal, what the turn is doing. */
function StatusLine({ chat }: { chat: ChatState }) {
  const prices = useApp((s) => s.prices);
  const model = useApp((s) => s.model ?? s.provider?.model ?? null);
  const mode = useApp((s) => s.permissionMode);
  const u = chat.usage;
  const cost = estimateCost(priceOf(prices, u.model ?? model), u);
  return (
    <div className="mx-auto flex w-full max-w-3xl flex-wrap items-center gap-x-3 px-6 pb-3 font-mono text-[11px] text-stone-500" data-testid="status-line">
      <span>{model ?? 'no model'}</span>
      {(u.input > 0 || u.output > 0) && (
        <span>
          <span className="text-cyan-700">↑{formatTokens(u.input)}</span> <span className="text-emerald-700">↓{formatTokens(u.output)}</span>
          {u.cached > 0 && <span className="text-fuchsia-700"> ⟲{formatTokens(u.cached)}</span>}
        </span>
      )}
      {cost !== null && cost > 0 && <span className="text-amber-700">~{formatUsd(cost)}</span>}
      {mode !== 'allow-all' && <span>{mode}</span>}
      {chat.goal && <span className="text-indigo-700">goal: {truncate(chat.goal.condition, 40)} ({chat.goal.turns})</span>}
      {chat.busy && <span className="truncate text-stone-700">{chat.status ?? 'working…'}</span>}
    </div>
  );
}

function Empty({ folder }: { folder: string | null }) {
  return (
    <div className="mt-24 text-center text-sm text-stone-500">
      <p className="text-base text-stone-800">What should we do{folder ? ` in ${folder}` : ''}?</p>
      <p className="mt-2">
        Type <code>/</code> for commands, for example <code>/browse find the release notes on example.com</code> or <code>/goal tests pass</code>.
      </p>
    </div>
  );
}

export function Chat() {
  const chat = useApp((s) => currentChat(s));
  const currentId = useApp((s) => s.currentId);
  const session = useApp((s) => currentSession(s));
  const draftFolder = useApp((s) => s.draft?.folder ?? null);
  const agentsOpen = useApp((s) => s.agentsOpen);
  const workerPending = useOrchestratorStore((s) =>
    currentId ? (s.sessions[currentId]?.pendingPermissions?.[0] ?? null) : null,
  );
  const pending = chat?.pending ?? workerPending;
  const loading = currentId !== null && !chat;
  const folder = session?.projectFolder ?? draftFolder;
  return (
    <main className="flex min-w-0 flex-1 flex-col bg-white">
      <header className="flex items-center gap-3 border-b border-stone-200 px-4 py-2">
        <div className="min-w-0">
          <h1 className="truncate text-sm font-medium text-stone-900">{session?.title || 'New session'}</h1>
          <p className="truncate font-mono text-[11px] text-stone-500">{folder ?? 'no folder'}</p>
        </div>
        <button
          type="button"
          onClick={() => useApp.setState({ agentsOpen: !agentsOpen })}
          aria-pressed={agentsOpen}
          className="ml-auto rounded-md px-2 py-1 text-xs text-stone-600 ring-1 ring-stone-200 hover:bg-stone-50"
        >
          Agents
        </button>
      </header>
      <Transcript key={currentId ?? 'draft'} blocks={chat?.blocks ?? []} empty={<Empty folder={folder} />} />
      {pending && <PermissionCard p={pending} />}
      {chat?.queued.map((q, i) => (
        <div key={i} className="mx-auto mb-1 flex w-full max-w-3xl items-center gap-2 px-6 text-xs text-stone-500" data-testid="queued-message">
          <span className="truncate">queued: {q.text}</span>
          <button type="button" onClick={() => takeBack(i)} className="ml-auto shrink-0 underline hover:text-stone-900">
            take back
          </button>
        </div>
      ))}
      <Composer busy={!!chat?.busy} disabled={loading} onSubmit={(t) => void submit(t)} onStop={() => void cancel()} />
      {chat && <StatusLine chat={chat} />}
    </main>
  );
}
