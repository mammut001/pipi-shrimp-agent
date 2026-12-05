const mockRunCoreChatTurn = jest.fn();

jest.mock('../tauriTransport', () => ({ TauriCoreTransport: class {} }));
jest.mock('../CoreClient', () => ({
  CoreClient: class {
    onEvent() {
      return () => undefined;
    }
  },
}));
jest.mock('../capabilities', () => ({ createDesktopCapabilityRegistry: () => undefined }));
jest.mock('../coreChatRuntime', () => ({
  runCoreChatTurn: (...args: unknown[]) => mockRunCoreChatTurn(...args),
  cancelCoreChatTurn: jest.fn(),
}));

import { runChatTurnViaCliCore } from '../cliCoreSeam';

async function permissionModeSentToCore(
  options: { allowedTools?: string[]; noTools?: boolean } | undefined,
): Promise<unknown> {
  mockRunCoreChatTurn.mockReset();
  mockRunCoreChatTurn.mockImplementation(async function* () {
    // no events
  });
  for await (const event of runChatTurnViaCliCore({ sessionId: 's1', messages: [], options })) {
    void event;
  }
  expect(mockRunCoreChatTurn).toHaveBeenCalledTimes(1);
  return (mockRunCoreChatTurn.mock.calls[0]![1] as { permissionMode?: unknown }).permissionMode;
}

describe('runChatTurnViaCliCore permission mode per desktop mode', () => {
  it('Ask (noTools) sends deny so the core refuses every tool call', async () => {
    expect(await permissionModeSentToCore({ noTools: true })).toBe('deny');
  });

  it('Ask still denies when an allowlist is also present', async () => {
    expect(await permissionModeSentToCore({ noTools: true, allowedTools: ['read_file'] })).toBe('deny');
  });

  it('Plan (allowedTools) sends allow-read-only', async () => {
    expect(await permissionModeSentToCore({ allowedTools: ['read_file'] })).toBe('allow-read-only');
  });

  it('Danger (no restrictions) sends no permission mode, so the core default applies', async () => {
    expect(await permissionModeSentToCore({})).toBeUndefined();
    expect(await permissionModeSentToCore(undefined)).toBeUndefined();
  });
});
