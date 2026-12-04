import { describe, expect, it } from '@jest/globals';
import { toApiConfig, CLI_CONFIG_ID, refreshCliProviderOnFocus } from '../cliProvider';

describe('toApiConfig (provider exported by `pipishrimp config export`)', () => {
  it('maps the exported provider onto an app config', () => {
    const cfg = toApiConfig({
      id: 'anthropic',
      style: 'anthropic',
      baseUrl: 'https://api.anthropic.com/v1',
      model: 'claude-sonnet-5-5',
      apiKey: 'sk-test',
      name: 'Anthropic',
    });
    expect(cfg).toMatchObject({
      id: CLI_CONFIG_ID,
      name: 'Anthropic (pipishrimp)',
      provider: 'anthropic',
      model: 'claude-sonnet-5-5',
      apiKey: 'sk-test',
      apiFormat: 'anthropic',
      baseUrl: 'https://api.anthropic.com/v1',
    });
  });

  it('rejects an incomplete export instead of half-configuring the app', () => {
    expect(toApiConfig({ id: 'anthropic', model: 'm' })).toBeNull();
    expect(toApiConfig({ id: 'anthropic', apiKey: 'k' })).toBeNull();
    expect(toApiConfig({ id: '', apiKey: 'k', model: 'm' })).toBeNull();
  });
});

describe('refreshCliProviderOnFocus', () => {
  it('does nothing outside the Tauri webview', async () => {
    await expect(refreshCliProviderOnFocus(Date.now() + 10 * 60 * 1000)).resolves.toBeUndefined();
  });
});
