import { createSession } from '../chat';

describe('createSession', () => {
  it('starts new sessions in Danger (the CLI-matching default) with the lockstep permission mode', () => {
    const session = createSession('Chat 1');
    expect(session.executionMode).toBe('danger');
    expect(session.permissionMode).toBe('auto-edits');
  });

  it('lets automated or remote callers opt into a different mode explicitly', () => {
    expect(createSession('t', null, undefined, 'ask')).toMatchObject({
      executionMode: 'ask',
      permissionMode: 'plan-only',
    });
    expect(createSession('t', null, undefined, 'plan')).toMatchObject({
      executionMode: 'plan',
      permissionMode: 'plan-only',
    });
  });
});
