import type { TelegramBinding, TelegramTask } from '@/types/telegramTask';

const mockInvoke = jest.fn();
const mockAddMessageToSession = jest.fn();
let storeSessions: Array<Record<string, unknown>> = [];

jest.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

jest.mock('@/store/createChatStore', () => ({
  useChatStore: {
    getState: () => ({
      // The desktop is in Danger (the new-chat default) while Telegram creates a task.
      currentSession: () => ({
        id: 'current-session',
        projectId: 'project-1',
        model: 'gpt-test',
        executionMode: 'danger',
        permissionMode: 'auto-edits',
      }),
      addMessageToSession: (...args: unknown[]) => mockAddMessageToSession(...args),
    }),
    setState: (
      updater: (state: { sessions: Array<Record<string, unknown>> }) => { sessions: Array<Record<string, unknown>> },
    ) => {
      storeSessions = updater({ sessions: storeSessions }).sessions;
    },
  },
}));

import { createTelegramTaskSession } from '../sessionMirror';

const binding = {
  chatId: 1,
  chatType: 'private',
  displayName: 'Owner',
  isOwner: true,
  autoRun: true,
  allowedModes: [],
  defaultPermissionMode: 'bypass',
  createdAt: 0,
  updatedAt: 0,
} as unknown as TelegramBinding;

const task = { id: 'task-1', prompt: 'do the thing' } as TelegramTask;

describe('createTelegramTaskSession', () => {
  beforeEach(() => {
    storeSessions = [];
    mockInvoke.mockReset().mockResolvedValue(undefined);
    mockAddMessageToSession.mockReset().mockResolvedValue(undefined);
  });

  it('records remote-created sessions as Ask, never the desktop new-chat default (Danger)', async () => {
    const session = await createTelegramTaskSession(task, binding);

    expect(session.executionMode).toBe('ask');
    expect(session.permissionMode).toBe('plan-only');
    expect(storeSessions[0]).toMatchObject({ id: session.id, executionMode: 'ask' });
    const saved = mockInvoke.mock.calls.find(([cmd]) => cmd === 'db_save_session')?.[1] as {
      session: { execution_mode: string; permission_mode: string };
    };
    expect(saved.session).toMatchObject({ execution_mode: 'ask', permission_mode: 'plan-only' });
  });
});
