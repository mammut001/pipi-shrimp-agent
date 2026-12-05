/**
 * Danger / execution-mode defaults affordance.
 *
 * Pure copy + status metadata (trigger aria-description, Danger warning dialog):
 *  - new sessions default to Danger, like the CLI
 *  - Ask is chat only, Plan is read-only
 *  - Danger enables tools but still confirms destructive ops
 *
 * Does not change permission/security policy — UI/copy only.
 */

import type { TranslationKeys } from '@/i18n/types';
import {
  getExecutionMode,
  type ActiveExecutionModeId,
  type ExecutionModeId,
} from './registry';

export type ExecutionModeAffordance = {
  modeId: ActiveExecutionModeId;
  /** i18n key for the mode hint (trigger aria-description, Danger warning dialog) */
  hintKey: keyof TranslationKeys;
  /** Stable test id for the hint */
  testId: string;
  /** True when this mode is the product default for new sessions */
  isDefault: boolean;
  /** True when shell / mutating tools may run (Danger only) */
  toolsActive: boolean;
  /** True when risky categories still go through approval gates */
  riskyApprovalsRemain: boolean;
};

const AFFORDANCE_BY_MODE: Readonly<Record<ActiveExecutionModeId, Omit<ExecutionModeAffordance, 'modeId'>>> =
  Object.freeze({
    ask: {
      hintKey: 'executionMode.affordance.ask',
      testId: 'execution-mode-affordance-ask',
      isDefault: false,
      toolsActive: false,
      riskyApprovalsRemain: true,
    },
    plan: {
      hintKey: 'executionMode.affordance.plan',
      testId: 'execution-mode-affordance-plan',
      isDefault: false,
      toolsActive: false,
      riskyApprovalsRemain: true,
    },
    danger: {
      hintKey: 'executionMode.affordance.danger',
      testId: 'execution-mode-affordance-danger',
      isDefault: true,
      toolsActive: true,
      riskyApprovalsRemain: true,
    },
  });

/**
 * Resolve the compact defaults / tools status affordance for a mode id
 * (including legacy aliases via getExecutionMode).
 */
export function getExecutionModeAffordance(
  modeId: ExecutionModeId | string | null | undefined,
): ExecutionModeAffordance {
  const profile = getExecutionMode(modeId);
  const base = AFFORDANCE_BY_MODE[profile.id];
  return {
    modeId: profile.id,
    ...base,
    // Keep isDefault aligned with registry so a future default change stays consistent.
    isDefault: profile.isDefault,
  };
}

/** Greppable English summary used in docs / soak notes (not user-facing). */
export function describeExecutionModeAffordance(
  modeId: ExecutionModeId | string | null | undefined,
): string {
  const a = getExecutionModeAffordance(modeId);
  if (a.modeId === 'ask') {
    return 'Ask: chat only, no tools';
  }
  if (a.modeId === 'plan') {
    return 'Plan: read-only tools; Danger needed for shell/writes';
  }
  return 'Danger (default for new chats): tools/shell active; destructive ops still confirm';
}
