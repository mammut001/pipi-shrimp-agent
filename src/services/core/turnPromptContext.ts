/**
 * The desktop computes the relevant memories and the project's core.md while it prepares a message
 * (sendMessagePreparation.ts), but with the core engine on its own prompt is not used. This hands those
 * two pieces to the turn that follows, so they can reach the core as part of `systemPromptSuffix`.
 * Taken once per turn: a stale value from an earlier turn is never reused.
 */
export interface TurnPromptContext {
  memoryContext?: string;
  coreMdContent?: string;
}

const pending = new Map<string, TurnPromptContext>();
const MAX_PENDING = 64;

export function setTurnPromptContext(sessionId: string, ctx: TurnPromptContext): void {
  pending.delete(sessionId);
  pending.set(sessionId, ctx);
  for (const key of [...pending.keys()].slice(0, Math.max(0, pending.size - MAX_PENDING))) pending.delete(key);
}

/** The context prepared for this session's next turn, once. */
export function takeTurnPromptContext(sessionId: string): TurnPromptContext | undefined {
  const ctx = pending.get(sessionId);
  pending.delete(sessionId);
  return ctx;
}
