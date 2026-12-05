import { beforeEach, describe, expect, it, jest } from '@jest/globals';

const mockViaCore = jest.fn((_args: unknown) => (async function* () {})());
const mockSuffix = jest.fn((_id: string) => '');

jest.mock('@/services/core/cliCoreSeam', () => ({
  shouldUseCliCore: () => true,
  runChatTurnViaCliCore: (args: unknown) => mockViaCore(args),
}));
jest.mock('@/services/core/desktopPromptSuffix', () => ({
  readDesktopPromptSuffix: (id: string) => mockSuffix(id),
}));
jest.mock('@/store', () => ({
  useChatStore: { getState: () => ({ sessions: [] }) },
  useSettingsStore: { getState: () => ({ agentSettings: {} }) },
}));
jest.mock('../runtime/SessionRuntime', () => ({ getSessionHandle: jest.fn() }));

import { runChatTurn } from '../QueryEngine';

describe('runChatTurn core seam suffix', () => {
  beforeEach(() => jest.clearAllMocks());

  it('forwards the desktop prompt suffix to the core seam', () => {
    mockSuffix.mockReturnValue('## Persona\nBe terse');
    runChatTurn('s1', [], 'legacy prompt', '/root');
    expect(mockSuffix).toHaveBeenCalledWith('s1');
    expect(mockViaCore).toHaveBeenCalledWith(
      expect.objectContaining({ sessionId: 's1', projectRoot: '/root', systemPromptSuffix: '## Persona\nBe terse' }),
    );
  });

  it('omits the key when there is no suffix', () => {
    mockSuffix.mockReturnValue('');
    runChatTurn('s1', [], 'legacy prompt');
    expect(mockViaCore.mock.calls[0][0]).not.toHaveProperty('systemPromptSuffix');
  });
});
