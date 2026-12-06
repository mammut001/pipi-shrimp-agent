import type { OrchestratorConfig } from '@/core/protocol';
import { applySlotModel } from '@/ui/orchestrator/orchestratorConfigApi';

const full: OrchestratorConfig = {
  enabled: true,
  orchestratorModel: 'main-m',
  defaultWorkerModel: 'sub-m',
  workerModels: { explore: 'e-m', code: 'c-m' },
  workerProfiles: { tester: { role: 'review', model: 'p-m', prompt: 'be strict' }, zed: { role: 'code' } },
  maxConcurrent: 3,
  autoContinue: true,
  future: { x: 1 },
} as OrchestratorConfig;

describe('applySlotModel', () => {
  it('main and subs set one field and keep everything else', () => {
    expect(applySlotModel(full, { kind: 'main' }, 'new')).toEqual({ ...full, orchestratorModel: 'new' });
    expect(applySlotModel(full, { kind: 'subs' }, ' new ')).toEqual({ ...full, defaultWorkerModel: 'new' });
  });

  it('role sets workerModels[role] and keeps the other roles', () => {
    const r = applySlotModel(full, { kind: 'role', role: 'review' }, 'r-m');
    expect(r.workerModels).toEqual({ explore: 'e-m', code: 'c-m', review: 'r-m' });
    expect(r.workerProfiles).toEqual(full.workerProfiles);
  });

  it('profile sets only its model, keeping role and prompt', () => {
    const r = applySlotModel(full, { kind: 'profile', name: 'zed' }, 'z-m');
    expect(r.workerProfiles).toEqual({ ...full.workerProfiles, zed: { role: 'code', model: 'z-m' } });
    expect(r.workerModels).toEqual(full.workerModels);
  });

  it('null or empty removes the field (inherit)', () => {
    const noMain = applySlotModel(full, { kind: 'main' }, null);
    expect('orchestratorModel' in noMain).toBe(false);
    expect(noMain.defaultWorkerModel).toBe('sub-m');
    expect('defaultWorkerModel' in applySlotModel(full, { kind: 'subs' }, '')).toBe(false);
    expect(applySlotModel(full, { kind: 'role', role: 'explore' }, null).workerModels).toEqual({ code: 'c-m' });
    expect(applySlotModel(full, { kind: 'profile', name: 'tester' }, null).workerProfiles?.tester).toEqual({ role: 'review', prompt: 'be strict' });
  });

  it('removing the last role model drops the empty workerModels map', () => {
    const one: OrchestratorConfig = { enabled: false, workerModels: { explore: 'e' } };
    expect(applySlotModel(one, { kind: 'role', role: 'explore' }, null)).toEqual({ enabled: false });
  });

  it('does not mutate its input', () => {
    const copy = JSON.parse(JSON.stringify(full));
    applySlotModel(full, { kind: 'role', role: 'code' }, null);
    applySlotModel(full, { kind: 'profile', name: 'tester' }, 'x');
    expect(full).toEqual(copy);
  });

  it('no persisted config yet creates a disabled one with only that field', () => {
    expect(applySlotModel(null, { kind: 'main' }, 'm')).toEqual({ enabled: false, orchestratorModel: 'm' });
    expect(applySlotModel(undefined, { kind: 'role', role: 'code' }, 'c')).toEqual({ enabled: false, workerModels: { code: 'c' } });
    expect(applySlotModel(null, { kind: 'subs' }, null)).toEqual({ enabled: false });
  });

  it('a missing profile is an error, never a partial write', () => {
    expect(() => applySlotModel(full, { kind: 'profile', name: 'nope' }, 'x')).toThrow(/nope/);
    expect(() => applySlotModel(null, { kind: 'profile', name: 'nope' }, 'x')).toThrow();
  });
});
