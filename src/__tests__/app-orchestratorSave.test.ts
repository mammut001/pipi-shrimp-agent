/**
 * `config.get('orchestrator')` comes back with secret-looking values replaced by "[redacted]".
 * Writing that back would store the placeholder as the real value, so the save must refuse.
 */
import type { Host } from '@/core/host';
import type { OrchestratorConfig } from '@/core/protocol';
import { boot, setOrchestrator } from '@/store/app';
import { useOrchestratorStore } from '@/store/orchestrator';
import { FakeTransport, tick } from './fakeTransport';

const t = new FakeTransport();
/** What the core holds; `config.set` writes it back. */
let stored: unknown = { enabled: false };

t.handlers['session.list'] = () => ({ sessions: [] });
t.handlers['config.get'] = (p: { key: string }) => ({ key: p.key, value: p.key === 'orchestrator' ? stored : null });
t.handlers['config.set'] = (p: { key: string; value: unknown }) => {
  if (p.key === 'orchestrator') stored = p.value;
  return { key: p.key };
};

const host: Host = {
  transport: t,
  async cli(args) {
    if (args[0] === 'config' && args[1] === 'export') {
      return { ok: true, stdout: JSON.stringify({ id: 'openai', style: 'openai', model: 'm1', apiKey: 'sk-test' }), stderr: '' };
    }
    if (args[0] === 'pricing') return { ok: true, stdout: JSON.stringify({ models: {} }), stderr: '' };
    if (args[0] === 'plugin' && args[1] === 'commands') return { ok: true, stdout: '[]', stderr: '' };
    return { ok: true, stdout: '', stderr: '' };
  },
  pickFolder: async () => null,
  confirm: async () => true,
  installPlugin: async () => ({ installed: false, message: '' }),
};

const settle = async () => {
  for (let i = 0; i < 20; i++) await tick();
};

beforeAll(async () => {
  localStorage.clear();
  await boot({ host });
  await settle();
});

it('refuses to write a config that holds "[redacted]"', async () => {
  stored = {
    enabled: false,
    workerProfiles: { 'token-x': { role: 'code', prompt: '[redacted]' } },
  };
  const sets = t.callsOf('config.set').length;

  await expect(setOrchestrator(true)).rejects.toThrow(/redacted/);
  expect(t.callsOf('config.set')).toHaveLength(sets);
  expect(stored).toMatchObject({ enabled: false });
  expect(useOrchestratorStore.getState().orchestratorConfig?.enabled).not.toBe(true);
});

it('a config without redaction is written and kept in the store', async () => {
  stored = { enabled: false, defaultWorkerModel: 'sub-m' };
  await setOrchestrator(true);

  expect(t.callsOf('config.set').at(-1)?.params).toEqual({
    key: 'orchestrator',
    value: { enabled: true, defaultWorkerModel: 'sub-m' },
  });
  expect(stored).toEqual({ enabled: true, defaultWorkerModel: 'sub-m' });
  const cfg: OrchestratorConfig | null = useOrchestratorStore.getState().orchestratorConfig;
  expect(cfg).toEqual({ enabled: true, defaultWorkerModel: 'sub-m' });
});
