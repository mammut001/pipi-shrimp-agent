import { describe, expect, it } from '@jest/globals';

import {
  EXECUTION_MODES,
  FAIL_CLOSED_EXECUTION_MODE_ID,
  getAllowedToolsForMode,
  getDefaultExecutionMode,
  getExecutionMode,
  hydrateSessionModes,
  isDefaultMode,
  isExecutionModeId,
  isToolAllowedForMode,
  modeRequiresWarning,
  normalizeExecutionModeId,
  resolveComposerExecutionModeId,
  resolvePermissionMode,
  resolveSessionExecutionModeId,
  executionModeFromPermissionMode,
} from '../index';

describe('executionMode three-mode registry', () => {
  it('exposes exactly Ask, Plan, Danger', () => {
    expect(EXECUTION_MODES.map((mode) => mode.id)).toEqual(['ask', 'plan', 'danger']);
  });

  it('keeps Danger as the default for new sessions and the only warning/dangerous mode', () => {
    expect(getDefaultExecutionMode().id).toBe('danger');
    expect(isDefaultMode('ask')).toBe(false);
    expect(isDefaultMode('plan')).toBe(false);
    expect(isDefaultMode('danger')).toBe(true);
    expect(modeRequiresWarning('danger')).toBe(true);
    expect(modeRequiresWarning('ask')).toBe(false);
    expect(modeRequiresWarning('plan')).toBe(false);
    expect(EXECUTION_MODES.filter((mode) => mode.riskLevel === 'dangerous').map((mode) => mode.id)).toEqual(['danger']);
  });

  it('attaches a real harness to all three modes', () => {
    for (const mode of EXECUTION_MODES) {
      expect(mode.systemPromptSuffix.trim().length).toBeGreaterThan(80);
      expect(mode.systemPromptSuffix).toContain('HARNESS');
    }
    expect(getExecutionMode('danger').systemPromptSuffix).toContain('double-check');
  });

  it('maps active modes to the legacy permission hook layer conservatively', () => {
    expect(resolvePermissionMode('ask')).toBe('plan-only');
    expect(resolvePermissionMode('plan')).toBe('plan-only');
    expect(resolvePermissionMode('danger')).toBe('auto-edits');
  });

  it('accepts historical ids only as migration aliases', () => {
    for (const id of ['ask', 'plan', 'danger', 'debug', 'agent', 'bypass']) {
      expect(isExecutionModeId(id)).toBe(true);
    }
    expect(normalizeExecutionModeId('debug')).toBe('plan');
    expect(normalizeExecutionModeId('agent')).toBe('plan');
    expect(normalizeExecutionModeId('bypass')).toBe('danger');
    expect(getExecutionMode('debug').id).toBe('plan');
    expect(getExecutionMode('agent').id).toBe('plan');
    expect(getExecutionMode('bypass').id).toBe('danger');
    expect(isExecutionModeId('garbage')).toBe(false);
  });

  it('fails unknown execution mode values closed to Ask', () => {
    expect(getExecutionMode('not-a-mode').id).toBe('ask');
    expect(getExecutionMode(null).id).toBe('ask');
    expect(getExecutionMode(undefined).id).toBe('ask');
  });
});

describe('executionMode tool harnesses', () => {
  it('Ask is chat-only', () => {
    expect(getAllowedToolsForMode('ask')).toEqual([]);
    expect(isToolAllowedForMode('ask', 'read_file')).toBe(false);
    expect(isToolAllowedForMode('ask', 'write_file')).toBe(false);
  });

  it('Plan is read-only', () => {
    expect(isToolAllowedForMode('plan', 'read_file')).toBe(true);
    expect(isToolAllowedForMode('plan', 'list_files')).toBe(true);
    expect(isToolAllowedForMode('plan', 'search_files')).toBe(true);
    expect(isToolAllowedForMode('plan', 'write_file')).toBe(false);
    expect(isToolAllowedForMode('plan', 'delete_file')).toBe(false);
    expect(isToolAllowedForMode('plan', 'execute_command')).toBe(false);
    expect(isToolAllowedForMode('plan', 'browser_click')).toBe(false);
    expect(isToolAllowedForMode('plan', 'save_plan_doc')).toBe(false);
  });

  it('Danger exposes the full tool catalog while approval is handled separately', () => {
    expect(getAllowedToolsForMode('danger')).toBeUndefined();
    expect(isToolAllowedForMode('danger', 'read_file')).toBe(true);
    expect(isToolAllowedForMode('danger', 'write_file')).toBe(true);
    expect(isToolAllowedForMode('danger', 'delete_file')).toBe(true);
    expect(isToolAllowedForMode('danger', 'execute_command')).toBe(true);
    expect(isToolAllowedForMode('danger', 'browser_click')).toBe(true);
    expect(isToolAllowedForMode('danger', 'ssh_exec')).toBe(true);
  });
});

describe('executionMode persistence compatibility', () => {
  it('normalizes historical persisted execution ids without escalation', () => {
    expect(resolveSessionExecutionModeId({ executionMode: 'debug', permissionMode: 'auto-edits' })).toBe('plan');
    expect(resolveSessionExecutionModeId({ executionMode: 'agent', permissionMode: 'auto-edits' })).toBe('plan');
    expect(resolveSessionExecutionModeId({ executionMode: 'bypass', permissionMode: 'bypass' })).toBe('danger');
  });

  it('migrates rows that only have legacy permissionMode conservatively', () => {
    expect(executionModeFromPermissionMode('plan-only')).toBe('plan');
    expect(executionModeFromPermissionMode('auto-edits')).toBe('plan');
    expect(executionModeFromPermissionMode('standard')).toBe('plan');
    expect(executionModeFromPermissionMode('bypass')).toBe('danger');
    expect(executionModeFromPermissionMode(undefined)).toBe('ask');
  });

  it('lets explicit executionMode win and fails corrupt ids closed', () => {
    expect(resolveSessionExecutionModeId({ executionMode: 'ask', permissionMode: 'bypass' })).toBe('ask');
    expect(resolveSessionExecutionModeId({ executionMode: 'garbage', permissionMode: 'bypass' })).toBe('ask');
  });

  it('fails closed to Ask (not the Danger default) for missing or corrupt persisted modes', () => {
    expect(FAIL_CLOSED_EXECUTION_MODE_ID).toBe('ask');
    expect(getDefaultExecutionMode().id).not.toBe(FAIL_CLOSED_EXECUTION_MODE_ID);
    // Existing sessions with no saved mode keep resolving to Ask.
    expect(resolveSessionExecutionModeId({})).toBe('ask');
    expect(resolveSessionExecutionModeId({ permissionMode: undefined })).toBe('ask');
    expect(resolveSessionExecutionModeId({ executionMode: undefined })).toBe('ask');
    expect(resolveSessionExecutionModeId({ executionMode: 'not-a-mode' })).toBe('ask');
    expect(hydrateSessionModes({})).toMatchObject({ executionMode: 'ask', permissionMode: 'plan-only' });
    // Saved modes are untouched by the default flip.
    expect(resolveSessionExecutionModeId({ executionMode: 'ask' })).toBe('ask');
    expect(resolveSessionExecutionModeId({ executionMode: 'plan' })).toBe('plan');
    expect(resolveSessionExecutionModeId({ executionMode: 'danger' })).toBe('danger');
    // A caller that looked a session up and found nothing must NOT gain tools: fail closed.
    expect(resolveSessionExecutionModeId(undefined)).toBe('ask');
    expect(resolveSessionExecutionModeId(null)).toBe('ask');
  });

  it('only the composer resolver shows the new-chat default (or the mode picked for the next chat)', () => {
    expect(resolveComposerExecutionModeId(undefined)).toBe('danger');
    expect(resolveComposerExecutionModeId(null)).toBe('danger');
    expect(resolveComposerExecutionModeId(null, 'ask')).toBe('ask');
    expect(resolveComposerExecutionModeId(undefined, 'plan')).toBe('plan');
    expect(resolveComposerExecutionModeId(null, 'bypass')).toBe('danger'); // legacy alias normalises
    // an unknown pending value is ignored, never trusted
    expect(resolveComposerExecutionModeId(null, 'nonsense' as never)).toBe('danger');
    // with a session, the session wins over any pending pick
    expect(resolveComposerExecutionModeId({ executionMode: 'plan' }, 'ask')).toBe('plan');
    expect(resolveComposerExecutionModeId({}, 'danger')).toBe('ask'); // legacy row without a mode
  });

  it('hydrates executionMode and permissionMode in lockstep', () => {
    expect(hydrateSessionModes({ executionMode: 'ask' })).toMatchObject({ executionMode: 'ask', permissionMode: 'plan-only' });
    expect(hydrateSessionModes({ executionMode: 'plan' })).toMatchObject({ executionMode: 'plan', permissionMode: 'plan-only' });
    expect(hydrateSessionModes({ executionMode: 'danger' })).toMatchObject({ executionMode: 'danger', permissionMode: 'auto-edits' });
    expect(hydrateSessionModes({ executionMode: 'agent' })).toMatchObject({ executionMode: 'plan', permissionMode: 'plan-only' });
  });
});
