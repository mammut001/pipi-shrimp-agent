# Danger mode defaults affordance (scout leftover)

**Principle:** prove + persist + observe — no security-model redesign; no `SessionRuntime` / `queryLoop` rewrite.

Companion scout: [`soak-polish-scout.md`](./soak-polish-scout.md) · plan: [`soak-polish-plan.md`](./soak-polish-plan.md) · modes: [`concepts/execution-modes.md`](./concepts/execution-modes.md)

## Claims

| Claim | Proof |
| --- | --- |
| **New sessions default to Danger (like the CLI)** | Registry `isDefault: true` on Danger only; `createSession()` yields `executionMode: 'danger'`; the Telegram mirror passes `'ask'` explicitly |
| **Existing sessions are not changed** | `FAIL_CLOSED_EXECUTION_MODE_ID = 'ask'` is used for corrupt/missing persisted modes (`guards.ts`, `registry.ts`); only the no-session composer shows the default |
| **Ask really means no tools under the core** | `cliCoreSeam` maps `noTools` to core permission mode `deny` (Plan: `allow-read-only`; Danger: none, core default allow-all) |
| **Danger ≠ legacy Bypass auto-approve** | Danger keeps `permissionMode: auto-edits`; the core still confirms destructive calls every time; warning body + defaults line (`execution-mode-danger-warning-defaults`) say so |
| **No hint row, no Default badge, no switch link** | Affordance copy only feeds the trigger `aria-description`/`title` and the Danger warning dialog; manual switch to Danger still opens DangerWarningDialog |
| **Shell/general upgrade recommends Danger** | Upgrade modal `reason===general` shows `execution-mode-upgrade-recommend-danger`; body copy leads with Danger (Plan is read-only) |
| **Policy recovery names Danger** | Pre-send + `tryRecoverFromToolPolicyError` notify with `executionMode.upgrade.switchedToDanger` / `switchedToPlan` |

## Entry points

```
src/services/executionMode/modeAffordance.ts
src/services/executionMode/registry.ts
src/components/chatInput/ExecutionModeDropdown.tsx
src/i18n/locales/en-US.ts / zh-CN.ts
docs/concepts/execution-modes.md
```

## Intentionally not this leftover

- Changing the mode of existing sessions (they keep their saved mode; unreadable values fail closed to Ask)
- Restoring Bypass auto-everything / removing risky approval gates
- Project Folder / stream finalize / SessionRuntime redesign
- Playwright mega E2E

## Ask → Danger friction

- No composer hint row or one-click link: new chats already start in Danger.
- Shell/command tool-need (`general`) in Ask still highlights Danger as recommended in the upgrade modal.
- Ask tool-policy recovery notifies with Danger/Plan copy so soaks do not look “broken”.

## Jest

```bash
pnpm exec jest \
  src/services/executionMode/__tests__/modeAffordance.test.ts \
  src/services/executionMode/__tests__/registry.test.ts \
  src/services/executionMode/__tests__/askModeToolNeed.test.ts \
  src/services/core/__tests__/cliCoreSeamPermission.test.ts \
  src/services/telegram/__tests__/sessionMirror.test.ts \
  src/types/__tests__/createSession.test.ts \
  src/components/chatInput/__tests__/ExecutionModeDropdown.test.tsx \
  src/store/chat/__tests__/chatStoreSendMessage.test.ts \
  --runInBand --no-coverage
```
