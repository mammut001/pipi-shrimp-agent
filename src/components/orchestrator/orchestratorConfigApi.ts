import type { AgentRole, OrchestratorConfig } from '@/services/core/protocol';
import { useOrchestratorStore } from '@/store/orchestratorStore';

/** Which model assignment of the persisted orchestrator config a picker edits. */
export type SlotTarget =
  | { kind: 'main' }
  | { kind: 'subs' }
  | { kind: 'role'; role: AgentRole }
  | { kind: 'profile'; name: string };

export interface OrchestratorConfigApi {
  loadModels(): Promise<{ models: string[] } | { error: string }>;
  /** Set (or with null/'' clear = inherit) one model assignment; every other field stays as persisted. */
  saveSlotModel(slot: SlotTarget, model: string | null): Promise<void>;
}

/**
 * Pure: the config with exactly one model field changed. Unknown fields, `enabled` and the other
 * slots are preserved; an empty model removes the field (and an emptied `workerModels` map).
 * With no persisted config yet the result is `{ enabled: false, <field> }`.
 */
export function applySlotModel(
  current: OrchestratorConfig | null | undefined,
  slot: SlotTarget,
  model: string | null,
): OrchestratorConfig {
  const m = model?.trim() || null;
  const next: OrchestratorConfig = { ...(current ?? { enabled: false }) };
  if (slot.kind === 'main' || slot.kind === 'subs') {
    const key = slot.kind === 'main' ? 'orchestratorModel' : 'defaultWorkerModel';
    if (m) next[key] = m;
    else delete next[key];
  } else if (slot.kind === 'role') {
    const models = { ...(next.workerModels ?? {}) };
    if (m) models[slot.role] = m;
    else delete models[slot.role];
    if (Object.keys(models).length > 0) next.workerModels = models;
    else delete next.workerModels;
  } else {
    const profile = next.workerProfiles?.[slot.name];
    if (!profile) throw new Error(`Worker profile "${slot.name}" does not exist.`);
    const { model: _old, ...rest } = profile;
    next.workerProfiles = { ...next.workerProfiles, [slot.name]: m ? { ...rest, model: m } : rest };
  }
  return next;
}

async function coreClient() {
  const seam = await import('@/services/core/cliCoreSeam');
  if (!seam.shouldUseCliCore()) throw new Error('The pipishrimp CLI core is not in use, so models cannot be listed or changed here.');
  return seam.getSharedCoreClient();
}

async function errorText(err: unknown): Promise<string> {
  const { mapCoreError } = await import('@/services/core/coreChatRuntime');
  return mapCoreError(err);
}

const coreApi: OrchestratorConfigApi = {
  async loadModels() {
    try {
      const { models } = await (await coreClient()).listModels();
      return { models: [...new Set(models.filter((x) => typeof x === 'string' && x))] };
    } catch (err) {
      return { error: await errorText(err) };
    }
  },
  saveSlotModel(slot, model) {
    // Serialized: the read happens inside the chain so two quick saves never merge onto a stale read.
    const run = saveChain.then(() => saveOnce(slot, model));
    saveChain = run.catch(() => undefined);
    return run;
  },
};

let saveChain: Promise<unknown> = Promise.resolve();

/** The core redacts secret-looking keys (e.g. a profile named "token-x") on config.get; writing that back would break the config. */
export function hasRedaction(v: unknown): boolean {
  if (v === '[redacted]') return true;
  if (v && typeof v === 'object') return Object.values(v).some(hasRedaction);
  return false;
}

async function saveOnce(slot: SlotTarget, model: string | null): Promise<void> {
  try {
    const client = await coreClient();
    const v = (await client.getConfig('orchestrator')).value;
    if (hasRedaction(v)) {
      throw new Error('The orchestrator config contains a redacted value (a worker profile name that looks like a secret, e.g. one containing "token" or "key"). Rename that profile in the CLI, then retry.');
    }
    const current = v && typeof v === 'object' ? (v as OrchestratorConfig) : null;
    const merged = applySlotModel(current, slot, model);
    await client.setConfig('orchestrator', merged);
    useOrchestratorStore.getState().setOrchestratorConfig(merged);
  } catch (err) {
    throw new Error(await errorText(err));
  }
}

let api: OrchestratorConfigApi = coreApi;

/** Tests and the dev demo inject a fake; call with no argument to restore the core-backed one. */
export function setOrchestratorConfigApi(next?: OrchestratorConfigApi): void {
  api = next ?? coreApi;
}
export const loadModels: OrchestratorConfigApi['loadModels'] = () => api.loadModels();
export const saveSlotModel: OrchestratorConfigApi['saveSlotModel'] = (slot, model) => api.saveSlotModel(slot, model);
