import { beforeEach, describe, expect, it, jest } from '@jest/globals';

let currentSession: Record<string, unknown> | null = null;
const saved: unknown[] = [];

jest.mock('@/store', () => ({
  useChatStore: { getState: () => ({ currentSession: () => currentSession }) },
}));
jest.mock('@/services/telegram/taskService', () => ({
  getTelegramBinding: jest.fn(async () => null),
  listTelegramBindings: jest.fn(async () => []),
  saveTelegramBinding: jest.fn(async (b: unknown) => {
    saved.push(b);
  }),
}));

import { ensureTelegramBindingForStart } from '../bindings';

const message = {
  message_id: 1,
  date: 1,
  text: '/start',
  chat: { id: 42, type: 'private', first_name: 'A' },
  from: { id: 42, is_bot: false, first_name: 'A' },
} as never;

describe('ensureTelegramBindingForStart bootstrap binding', () => {
  beforeEach(() => {
    saved.length = 0;
    currentSession = null;
  });

  it.each([
    ['a Danger desktop chat', { permissionMode: 'auto-edits', executionMode: 'danger' }],
    ['a standard desktop chat', { permissionMode: 'standard' }],
    ['a plan-only desktop chat', { permissionMode: 'plan-only' }],
    ['no desktop chat', null],
  ])('binds the owner chat to plan-only whatever the desktop is doing (%s)', async (_label, session) => {
    currentSession = session as Record<string, unknown> | null;
    const result = await ensureTelegramBindingForStart(message);
    expect(result.created).toBe(true);
    expect(result.binding?.defaultPermissionMode).toBe('plan-only');
    expect(saved).toHaveLength(1);
  });
});
