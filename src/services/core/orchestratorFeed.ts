/** Wires CoreClient events into the orchestrator store (workers, activity, cost). */
import { useOrchestratorStore } from '../../store/orchestratorStore';
import type { CoreClient } from './CoreClient';

const attached = new WeakMap<CoreClient, () => void>();

/** Idempotent per client; returns the unsubscribe. */
export function attachOrchestratorFeed(client: CoreClient): () => void {
  const existing = attached.get(client);
  if (existing) return existing;
  const off = client.onEvent((e) => useOrchestratorStore.getState().applyEvent(e));
  const unsubscribe = () => {
    off();
    attached.delete(client);
  };
  attached.set(client, unsubscribe);
  return unsubscribe;
}

/** Best effort: rebuild a session's workers from `agent.list`. */
export async function hydrateOrchestrator(client: CoreClient, coreSessionId: string): Promise<void> {
  try {
    const { agents } = await client.listAgents(coreSessionId);
    useOrchestratorStore.getState().hydrate(coreSessionId, agents);
  } catch {
    // best effort
  }
}

export async function cancelOrchestratorWorker(agentId: string): Promise<void> {
  const { getSharedCoreClient } = await import('./cliCoreSeam');
  const client = await getSharedCoreClient();
  await client.cancelAgent(agentId);
}
