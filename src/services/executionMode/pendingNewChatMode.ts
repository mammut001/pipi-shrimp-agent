/**
 * The mode a user picked in the composer BEFORE any chat exists. The next `startSession` consumes it,
 * so an explicit choice (e.g. Ask or Plan) is never dropped in favour of the new-chat default
 * (Danger). In-memory only: it never outlives the app and never touches existing sessions.
 */
import type { ExecutionModeId } from './registry';

let pending: ExecutionModeId | null = null;
const listeners = new Set<() => void>();

function emit(): void {
  listeners.forEach((listener) => listener());
}

export function setPendingNewChatMode(mode: ExecutionModeId | null): void {
  if (pending === mode) return;
  pending = mode;
  emit();
}

export function peekPendingNewChatMode(): ExecutionModeId | null {
  return pending;
}

/** Take the pending mode (and clear it): called when a new chat is created. */
export function consumePendingNewChatMode(): ExecutionModeId | null {
  const mode = pending;
  if (mode !== null) {
    pending = null;
    emit();
  }
  return mode;
}

/** For `useSyncExternalStore`. */
export function subscribePendingNewChatMode(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}
