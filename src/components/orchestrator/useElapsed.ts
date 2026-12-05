import { useEffect, useState } from 'react';

import { isRunning, type OrchWorker } from '@/store/orchestratorStore';

/** Live elapsed ms: ticks each second while running, the final value afterwards. */
export function useElapsed(w: Pick<OrchWorker, 'status' | 'startedAtMs' | 'elapsedMs'>): number {
  const running = isRunning(w);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!running) return undefined;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [running]);
  return running ? Math.max(0, now - w.startedAtMs) : (w.elapsedMs ?? 0);
}
