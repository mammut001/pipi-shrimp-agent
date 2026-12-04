/**
 * The desktop app uses the provider saved by the pipishrimp CLI (`pipishrimp login`): same
 * provider, model and key. The Tauri side runs `pipishrimp config export` (the CLI that stored
 * the key, so macOS does not ask again); the result lives in memory only, never persisted.
 */
import { useSettingsStore } from '@/store/settingsStore';
import type { ApiConfig } from '@/types/settings';

export const CLI_CONFIG_ID = 'pipishrimp-cli';

interface ExportedProvider {
  id: string;
  style?: string;
  baseUrl?: string;
  model?: string;
  apiKey?: string;
  name?: string;
}

type CliProviderResult =
  | { ok: true; provider: ExportedProvider }
  | { ok: false; error?: string };

export function toApiConfig(p: ExportedProvider): ApiConfig | null {
  if (!p.id || !p.apiKey || !p.model) return null;
  return {
    id: CLI_CONFIG_ID,
    name: `${p.name || p.id} (pipishrimp)`,
    provider: p.id as ApiConfig['provider'],
    apiKey: p.apiKey,
    ...(p.baseUrl ? { baseUrl: p.baseUrl } : {}),
    model: p.model,
    modelProviderId: p.id as ApiConfig['provider'],
    ...(p.style === 'anthropic' || p.style === 'openai' ? { apiFormat: p.style } : {}),
  };
}

function isTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

let inflight: Promise<void> | null = null;

/** Re-read the CLI's saved provider. Safe to call often; concurrent calls share one run. */
export function refreshCliProvider(): Promise<void> {
  if (!isTauri()) return Promise.resolve();
  if (inflight) return inflight;
  inflight = (async () => {
    const { setCliConfig } = useSettingsStore.getState();
    try {
      const { invoke } = await import('@tauri-apps/api/core');
      const res = await invoke<CliProviderResult>('cli_provider_config');
      if (res.ok) {
        const cfg = toApiConfig(res.provider);
        setCliConfig(cfg, cfg ? null : 'the pipishrimp config is incomplete; run `pipishrimp login`');
      } else {
        setCliConfig(null, res.error || 'pipishrimp is not configured; run `pipishrimp login`');
      }
    } catch (e) {
      setCliConfig(null, e instanceof Error ? e.message : String(e));
    } finally {
      inflight = null;
    }
  })();
  return inflight;
}
