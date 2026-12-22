import type { AgentRole, OrchestratorConfig } from '@/core/protocol';
import { ensureProvider, getClient, hasRedaction, updateOrchestratorConfig } from '@/store/app';

export { hasRedaction };

/** Which model assignment of the persisted orchestrator config a picker edits. */
export type SlotTarget =
  | { kind: 'main' }
  | { kind: 'subs' }
  | { kind: 'role'; role: AgentRole }
  | { kind: 'profile'; name: string };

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

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

export async function loadModels(): Promise<{ models: string[] } | { error: string }> {
  try {
    await ensureProvider();
    const { models } = await getClient().listModels();
    return { models: [...new Set(models.filter((x) => typeof x === 'string' && x))] };
  } catch (err) {
    return { error: message(err) };
  }
}

/** Set (or with null/'' clear = inherit) one model assignment; every other field stays as persisted. */
export function saveSlotModel(slot: SlotTarget, model: string | null): Promise<void> {
  return updateOrchestratorConfig((current) => applySlotModel(current, slot, model));
}
