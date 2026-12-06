import { useEffect } from 'react';

import { boot, retry, useApp } from '@/store/app';
import { Chat } from '@/ui/Chat';
import { AgentsPanel } from '@/ui/orchestrator/AgentsPanel';
import { Settings } from '@/ui/Settings';
import { Sidebar } from '@/ui/Sidebar';

function Blocked({ title, detail }: { title: string; detail: string | null }) {
  return (
    <div className="flex h-screen items-center justify-center bg-stone-50">
      <div className="max-w-md space-y-3 text-center">
        <img src="/shrimp-avatar.png" alt="" className="mx-auto h-16 w-16 rounded-full" />
        <h1 className="text-lg font-semibold text-stone-900">{title}</h1>
        {detail && <p className="whitespace-pre-wrap text-sm text-stone-600">{detail}</p>}
        <button type="button" onClick={() => void retry()} className="rounded-md bg-stone-900 px-4 py-1.5 text-sm text-white">
          Retry
        </button>
      </div>
    </div>
  );
}

export default function App() {
  const phase = useApp((s) => s.phase);
  const error = useApp((s) => s.error);
  const currentId = useApp((s) => s.currentId);
  const agentsOpen = useApp((s) => s.agentsOpen);
  const settingsOpen = useApp((s) => s.settingsOpen);

  useEffect(() => {
    void boot();
  }, []);

  if (phase === 'starting') return <Blocked title="Starting pipishrimp…" detail={null} />;
  if (phase === 'error') return <Blocked title="Could not start the pipishrimp core" detail={error} />;
  if (phase === 'no-provider') {
    return <Blocked title="Set up pipishrimp first" detail={`${error ?? ''}\n\nRun \`pipishrimp\` once in a terminal to choose a provider and key.`} />;
  }
  return (
    <div className="flex h-screen overflow-hidden text-stone-800">
      <Sidebar />
      <Chat />
      {agentsOpen && <AgentsPanel sessionId={currentId} />}
      {settingsOpen && <Settings />}
    </div>
  );
}
