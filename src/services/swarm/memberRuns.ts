/**
 * Registry of in-flight swarm member runs so lifecycle code (team disband,
 * agent interrupt) can cancel them without importing the core runner.
 * Dependency-free on purpose: lifecycle.ts and the core runner both use it.
 */
const runs = new Map<string, AbortController>();

export function registerMemberRun(agentId: string, controller: AbortController): () => void {
  runs.set(agentId, controller);
  return () => {
    if (runs.get(agentId) === controller) runs.delete(agentId);
  };
}

/** Abort the running member (core turn is cancelled by the runner). Returns whether one was running. */
export function cancelMemberRun(agentId: string): boolean {
  const c = runs.get(agentId);
  if (!c) return false;
  c.abort();
  return true;
}

export function cancelAllMemberRuns(): number {
  const all = [...runs.values()];
  runs.clear();
  all.forEach((c) => c.abort());
  return all.length;
}

export function isMemberRunActive(agentId: string): boolean {
  return runs.has(agentId);
}
