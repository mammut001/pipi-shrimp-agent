import { useOrchestratorStore } from '../../../store/orchestratorStore';
import { CoreClient } from '../CoreClient';
import { attachOrchestratorFeed, hydrateOrchestrator } from '../orchestratorFeed';
import { ev, FakeTransport, tick } from './fakeTransport';

const started = (seq: number) =>
  ev(
    seq,
    { type: 'agent_started', agentId: 'a1', parentSessionId: 'core-s1', agentSessionId: 'w1', role: 'code', model: 'm', task: 't' },
    null,
  );

function setup() {
  useOrchestratorStore.getState().reset();
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0 });
  return { t, client };
}

describe('orchestratorFeed', () => {
  it('feeds events to the store and attaches only once per client', async () => {
    const { t, client } = setup();
    await client.start();
    const off = attachOrchestratorFeed(client);
    expect(attachOrchestratorFeed(client)).toBe(off);
    t.emit(started(1));
    await tick();
    expect(useOrchestratorStore.getState().sessions['core-s1'].order).toEqual(['a1']);
    off();
    t.emit(ev(2, { type: 'agent_activity', agentId: 'a1', kind: 'text', summary: 'x' }, null));
    await tick();
    expect(useOrchestratorStore.getState().sessions['core-s1'].workers.a1.lastActivity).toBeNull();
  });

  it('hydrates from agent.list and swallows errors', async () => {
    const { t, client } = setup();
    t.handlers['agent.list'] = () => ({
      agents: [{ agentId: 'a1', parentSessionId: 'core-s1', sessionId: 'w1', role: 'code', model: 'm', task: 't', status: 'done', elapsedMs: 5 }],
    });
    await hydrateOrchestrator(client, 'core-s1');
    expect(t.callsOf('agent.list')[0].params).toEqual({ sessionId: 'core-s1' });
    expect(useOrchestratorStore.getState().sessions['core-s1'].workers.a1.status).toBe('done');
    t.handlers['agent.list'] = () => {
      throw new Error('boom');
    };
    await expect(hydrateOrchestrator(client, 'core-s1')).resolves.toBeUndefined();
  });
});
