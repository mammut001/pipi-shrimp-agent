/** @jest-environment jsdom */
import { act, fireEvent, render, screen } from '@testing-library/react';

import type { OrchestratorConfig } from '@/services/core/protocol';
import { useOrchestratorStore } from '@/store/orchestratorStore';
import { OrchestratorPanel } from '../OrchestratorPanel';
import { ModelPicker } from '../ModelPicker';
import { saveSlotModel, setOrchestratorConfigApi, type OrchestratorConfigApi } from '../orchestratorConfigApi';

jest.mock('@/i18n', () => ({
  t: (key: string, o?: Record<string, string | number>) => {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    let s: string = (require('@/i18n/locales/en-US').default as Record<string, string>)[key] ?? key;
    for (const [k, v] of Object.entries(o ?? {})) s = s.replace(`{${k}}`, String(v));
    return s;
  },
}));
jest.mock('@/services/core/orchestratorFeed', () => ({ cancelOrchestratorWorker: jest.fn() }));
const mockClient = { getConfig: jest.fn(), setConfig: jest.fn() };
let useCore = true;
jest.mock('@/services/core/cliCoreSeam', () => ({
  shouldUseCliCore: () => useCore,
  getSharedCoreClient: async () => mockClient,
}));

const flush = () => act(async () => { await Promise.resolve(); await Promise.resolve(); });

function fake(over: Partial<OrchestratorConfigApi> = {}): OrchestratorConfigApi & { saveSlotModel: jest.Mock } {
  return {
    loadModels: async () => ({ models: ['claude-opus-x', 'claude-sonnet-x', 'gpt-x'] }),
    saveSlotModel: jest.fn(async () => undefined),
    ...over,
  } as OrchestratorConfigApi & { saveSlotModel: jest.Mock };
}

afterEach(() => {
  setOrchestratorConfigApi();
  jest.useRealTimers();
});

describe('ModelPicker', () => {
  it('shows loading, then inherit + models with the current one marked', async () => {
    let resolve!: (v: { models: string[] }) => void;
    setOrchestratorConfigApi(fake({ loadModels: () => new Promise((r) => { resolve = r; }) }));
    render(<ModelPicker slot={{ kind: 'main' }} name="main" current="gpt-x" onClose={jest.fn()} />);
    expect(screen.getByTestId('orch-picker-loading')).toBeTruthy();
    await act(async () => resolve({ models: ['claude-opus-x', 'gpt-x'] }));
    const opts = screen.getAllByRole('option');
    expect(opts.map((o) => o.textContent)).toEqual(['inherit', 'claude-opus-x', '✓gpt-x']);
    expect(opts[2].getAttribute('aria-selected')).toBe('true');
    expect(opts[0].getAttribute('aria-selected')).toBe('false');
  });

  it('inherit is marked when nothing is set; typing filters and offers the typed id', async () => {
    setOrchestratorConfigApi(fake());
    render(<ModelPicker slot={{ kind: 'subs' }} name="sub-agents" current={null} onClose={jest.fn()} />);
    await flush();
    expect(screen.getAllByRole('option')[0].getAttribute('aria-selected')).toBe('true');
    fireEvent.change(screen.getByRole('combobox'), { target: { value: 'SONNET' } });
    expect(screen.getAllByRole('option').map((o) => o.textContent)).toEqual(['claude-sonnet-x', 'Use "SONNET"']);
  });

  it('Up/Down/Enter picks, saves, shows saved, then closes; Escape closes without saving', async () => {
    jest.useFakeTimers();
    const api = fake();
    setOrchestratorConfigApi(api);
    const onClose = jest.fn();
    render(<ModelPicker slot={{ kind: 'role', role: 'code' }} name="code" current={null} onClose={onClose} />);
    await flush();
    const input = screen.getByRole('combobox');
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    expect(input.getAttribute('aria-activedescendant')).toBe('orch-opt-m-2');
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(api.saveSlotModel).toHaveBeenCalledWith({ kind: 'role', role: 'code' }, 'claude-sonnet-x');
    await flush();
    expect(screen.getByTestId('orch-picker-saved')).toBeTruthy();
    expect(onClose).not.toHaveBeenCalled();
    act(() => { jest.advanceTimersByTime(1000); });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(onClose).toHaveBeenCalledTimes(2);
    expect(api.saveSlotModel).toHaveBeenCalledTimes(1);
  });

  it('selecting inherit saves null', async () => {
    const api = fake();
    setOrchestratorConfigApi(api);
    render(<ModelPicker slot={{ kind: 'main' }} name="main" current="gpt-x" onClose={jest.fn()} />);
    await flush();
    fireEvent.click(screen.getAllByRole('option')[0]);
    expect(api.saveSlotModel).toHaveBeenCalledWith({ kind: 'main' }, null);
  });

  it('a failed list falls back to a free-text id that can be saved', async () => {
    const api = fake({ loadModels: async () => ({ error: 'No model provider is configured.' }) });
    setOrchestratorConfigApi(api);
    render(<ModelPicker slot={{ kind: 'profile', name: 'tester' }} name="tester" current={null} onClose={jest.fn()} />);
    await flush();
    expect(screen.getByTestId('orch-picker-error').textContent).toContain('No model provider is configured.');
    expect(screen.queryByRole('listbox')).toBeNull();
    fireEvent.change(screen.getByPlaceholderText('Type a model id'), { target: { value: 'my-custom-id' } });
    fireEvent.keyDown(screen.getByPlaceholderText('Type a model id'), { key: 'Enter' });
    expect(api.saveSlotModel).toHaveBeenCalledWith({ kind: 'profile', name: 'tester' }, 'my-custom-id');
  });

  it('a failed save shows the error inline and stays open', async () => {
    const onClose = jest.fn();
    setOrchestratorConfigApi(fake({ saveSlotModel: jest.fn(async () => { throw new Error('boom'); }) }));
    render(<ModelPicker slot={{ kind: 'main' }} name="main" current={null} onClose={onClose} />);
    await flush();
    fireEvent.click(screen.getAllByRole('option')[1]);
    await flush();
    expect(screen.getByTestId('orch-picker-save-error').textContent).toContain('boom');
    expect(onClose).not.toHaveBeenCalled();
  });

  it('renders model ids as text and titles the full id', async () => {
    const evil = '<img src=x onerror=alert(1)>' + 'z'.repeat(80);
    setOrchestratorConfigApi(fake({ loadModels: async () => ({ models: [evil] }) }));
    const { container } = render(<ModelPicker slot={{ kind: 'main' }} name="main" current={null} onClose={jest.fn()} />);
    await flush();
    expect(container.querySelector('img')).toBeNull();
    const opt = screen.getAllByRole('option')[1];
    expect(opt.getAttribute('title')).toBe(evil);
    expect(opt.textContent!.length).toBeLessThan(60);
  });
});

describe('picker entry points', () => {
  const cfg: OrchestratorConfig = { enabled: true, defaultWorkerModel: 'sub-m' };
  beforeEach(() => {
    useOrchestratorStore.getState().reset();
    useOrchestratorStore.getState().setMode('on');
    useOrchestratorStore.getState().setOrchestratorConfig(cfg);
    setOrchestratorConfigApi(fake());
  });

  it('the main node opens it (click and Enter) with the main slot', async () => {
    render(<OrchestratorPanel chatSessionId="chat" />);
    fireEvent.click(screen.getByTestId('orch-main'));
    await flush();
    expect(screen.getByTestId('orch-model-picker').textContent).toContain('Model for main');
    fireEvent.keyDown(screen.getByTestId('orch-main'), { key: 'Enter' });
    expect(screen.queryByTestId('orch-model-picker')).toBeNull();
  });

  it('the bar button opens it for the sub-agents and shows the current model', async () => {
    render(<OrchestratorPanel chatSessionId="chat" />);
    expect(screen.getByTestId('orch-subs-model').textContent).toBe('sub-agents: sub-m');
    fireEvent.click(screen.getByTestId('orch-subs-model'));
    await flush();
    expect(screen.getByTestId('orch-model-picker').textContent).toContain('Model for sub-agents');
    expect(screen.getAllByRole('option').some((o) => o.getAttribute('aria-selected') === 'true')).toBe(false);
  });
});

describe('default core-backed api', () => {
  beforeEach(() => {
    useCore = true;
    mockClient.getConfig.mockReset();
    mockClient.setConfig.mockReset();
    useOrchestratorStore.getState().setOrchestratorConfig(null);
  });

  it('read-modify-write: one field changes, the full merged object is sent and the store refreshed', async () => {
    const stored = { enabled: true, maxConcurrent: 2, workerProfiles: { t: { role: 'review', prompt: 'p' } } };
    mockClient.getConfig.mockResolvedValue({ key: 'orchestrator', value: stored });
    mockClient.setConfig.mockResolvedValue(undefined);
    await saveSlotModel({ kind: 'profile', name: 't' }, 'm1');
    const expected = { ...stored, workerProfiles: { t: { role: 'review', prompt: 'p', model: 'm1' } } };
    expect(mockClient.setConfig).toHaveBeenCalledWith('orchestrator', expected);
    expect(useOrchestratorStore.getState().orchestratorConfig).toEqual(expected);
  });

  it('no persisted config creates a disabled one', async () => {
    mockClient.getConfig.mockResolvedValue({ key: 'orchestrator', value: null });
    await saveSlotModel({ kind: 'main' }, 'm');
    expect(mockClient.setConfig).toHaveBeenCalledWith('orchestrator', { enabled: false, orchestratorModel: 'm' });
  });

  it('a core failure becomes a readable error and nothing is stored', async () => {
    mockClient.getConfig.mockResolvedValue({ key: 'orchestrator', value: { enabled: true } });
    mockClient.setConfig.mockRejectedValue(new Error('invalid value'));
    await expect(saveSlotModel({ kind: 'main' }, 'm')).rejects.toThrow('invalid value');
    expect(useOrchestratorStore.getState().orchestratorConfig).toBeNull();
  });

  it('loadModels maps the core result and errors', async () => {
    const { loadModels } = await import('../orchestratorConfigApi');
    useCore = false;
    expect(await loadModels()).toEqual({ error: expect.stringContaining('not in use') });
  });
});

describe('ModelPicker review fixes', () => {
  it('Enter on the inherit button does not save the typed text; IME Enter is ignored', async () => {
    const api = fake({ loadModels: async () => ({ error: 'down' }) });
    setOrchestratorConfigApi(api);
    render(<ModelPicker slot={{ kind: 'main' }} name="main" current={null} onClose={jest.fn()} />);
    await flush();
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'foo' } });
    fireEvent.keyDown(screen.getByText('inherit'), { key: 'Enter' });
    expect(api.saveSlotModel).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(input, { key: 'Enter', keyCode: 229 });
    expect(api.saveSlotModel).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(api.saveSlotModel).toHaveBeenCalledWith({ kind: 'main' }, 'foo');
  });

  it('restores focus to the opener on unmount', async () => {
    setOrchestratorConfigApi(fake());
    const btn = document.createElement('button');
    document.body.appendChild(btn);
    btn.focus();
    const { unmount } = render(<ModelPicker slot={{ kind: 'main' }} name="main" current={null} onClose={jest.fn()} />);
    await flush();
    unmount();
    expect(document.activeElement).toBe(btn);
    btn.remove();
  });
});

describe('saveSlotModel safety', () => {
  beforeEach(() => { useCore = true; });
  it('serializes concurrent saves (second reads after the first wrote)', async () => {
    let stored: OrchestratorConfig | null = null;
    mockClient.getConfig.mockImplementation(async () => { const v = stored; await new Promise((r) => setTimeout(r, 10)); return { value: v }; });
    mockClient.setConfig.mockImplementation(async (_k: string, v: OrchestratorConfig) => { stored = v; });
    await Promise.all([saveSlotModel({ kind: 'subs' }, 'X'), saveSlotModel({ kind: 'role', role: 'code' }, 'Y')]);
    expect(stored).toEqual({ enabled: false, defaultWorkerModel: 'X', workerModels: { code: 'Y' } });
  });

  it('refuses to write back a redacted config', async () => {
    mockClient.setConfig.mockClear();
    mockClient.getConfig.mockResolvedValue({ value: { enabled: true, workerProfiles: { 'token-x': '[redacted]' } } });
    await expect(saveSlotModel({ kind: 'main' }, 'X')).rejects.toThrow(/redacted/);
    expect(mockClient.setConfig).not.toHaveBeenCalled();
  });
});
