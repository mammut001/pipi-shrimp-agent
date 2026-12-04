/**
 * Optional features ("extras"). The default app is Chat + Workflow; everything
 * else is opt-in from Settings and stays out of the way until enabled.
 */
import { create } from 'zustand';

export type ExtraId = 'autoresearch' | 'resume';

type ExtrasState = Record<ExtraId, boolean>;

const STORAGE_KEY = 'pipishrimp-extras';
const DEFAULTS: ExtrasState = { autoresearch: false, resume: false };

function load(): ExtrasState {
  try {
    const raw = typeof localStorage === 'undefined' ? null : localStorage.getItem(STORAGE_KEY);
    if (!raw) return { ...DEFAULTS };
    const parsed = JSON.parse(raw) as Partial<ExtrasState>;
    return {
      autoresearch: parsed.autoresearch === true,
      resume: parsed.resume === true,
    };
  } catch {
    return { ...DEFAULTS };
  }
}

function save(state: ExtrasState): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(state));
  } catch {
    // storage unavailable: the choice just lasts for this session
  }
}

interface ExtrasStore {
  extras: ExtrasState;
  setExtra: (id: ExtraId, enabled: boolean) => void;
}

export const useExtrasStore = create<ExtrasStore>((set, get) => ({
  extras: load(),
  setExtra: (id, enabled) => {
    const extras = { ...get().extras, [id]: enabled };
    save(extras);
    set({ extras });
  },
}));

export function isExtraEnabled(id: ExtraId): boolean {
  return useExtrasStore.getState().extras[id];
}
