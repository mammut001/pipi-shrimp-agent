/**
 * Barrel export for the execution-mode subsystem.
 */

export {
  EXECUTION_MODES,
  FAIL_CLOSED_EXECUTION_MODE_ID,
  getDefaultExecutionMode,
  getExecutionMode,
  isActiveExecutionModeId,
  isExecutionModeId,
  listExecutionModes,
  normalizeExecutionModeId,
  type ActiveExecutionModeId,
  type AllowedToolPolicy,
  type ApprovalPolicy,
  type ExecutionModeId,
  type ExecutionModeProfile,
  type LegacyExecutionModeId,
  type RiskLevel,
} from './registry';

export {
  getAllowedToolsForMode,
  isAdvancedMode,
  isDefaultMode,
  isToolAllowedForMode,
  isToolAllowedForProfile,
  modeRequiresWarning,
  resolvePermissionMode,
  resolveSessionExecutionModeId,
  resolveComposerExecutionModeId,
  executionModeFromPermissionMode,
  hydrateSessionModes,
} from './guards';

export { detectAskModeToolNeed, type AskModeToolNeed, type AskModeToolNeedReason } from './askModeToolNeed';
export {
  isAskModeToolFailureText,
  isGenericSafetyPolicyError,
  shouldOfferExecutionModeUpgrade,
} from './toolPolicyRecovery';

export {
  describeExecutionModeAffordance,
  getExecutionModeAffordance,
  type ExecutionModeAffordance,
} from './modeAffordance';

export {
  consumePendingNewChatMode,
  peekPendingNewChatMode,
  setPendingNewChatMode,
  subscribePendingNewChatMode,
} from './pendingNewChatMode';
