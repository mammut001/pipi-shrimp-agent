/**
 * `/goal`: keep working until a condition holds. A port of the CLI's `goal.rs`, so the desktop and
 * the CLI send the same prompts and read the same verdict lines.
 */
export const MAX_GOAL_TURNS = 20;

const VERDICT_RULE =
  'Verify the goal with real evidence (run the check, read the file) instead of assuming it. ' +
  'End your reply with exactly one last line: `GOAL MET`, or `GOAL NOT MET: <what remains>`, or ' +
  '`GOAL BLOCKED: <what you need from the user>` (only when you cannot go on without them: ' +
  'credentials, a decision, something hard to undo).';

export type Verdict =
  | { kind: 'met' }
  | { kind: 'not_met'; rest: string }
  | { kind: 'blocked'; why: string }
  | { kind: 'missing' };

export type Step =
  | { kind: 'done' }
  | { kind: 'continue'; prompt: string }
  | { kind: 'blocked'; why: string }
  | { kind: 'out_of_turns' };

export function firstPrompt(goal: string, task?: string): string {
  const lead = task?.trim() ? `${task.trim()}\n\nYou are done when this is true:` : 'Work until this goal is fully met:';
  return `${lead}\n\n${goal.trim()}\n\n${VERDICT_RULE}`;
}

export function continuePrompt(goal: string, verdict: Verdict): string {
  const status =
    verdict.kind === 'not_met' && verdict.rest
      ? `Status you reported: ${verdict.rest}\n`
      : verdict.kind === 'missing'
        ? 'Your last reply had no GOAL verdict line.\n'
        : '';
  return `The goal is not met yet: ${goal.trim()}\n${status}Keep working toward it. ${VERDICT_RULE}`;
}

/** Reads the verdict from the last four non-empty lines (a verdict quoted earlier does not count). */
export function parseVerdict(reply: string): Verdict {
  const lines = reply
    .split('\n')
    .filter((l) => l.trim())
    .reverse()
    .slice(0, 4);
  for (const line of lines) {
    const t = line.trim().replace(/^[*`>_ "]+|[*`>_ "]+$/g, '');
    const upper = t.toUpperCase();
    const rest = (n: number) => t.slice(n).replace(/^[:\- *`]+/, '').trim();
    if (upper.startsWith('GOAL NOT MET')) return { kind: 'not_met', rest: rest('GOAL NOT MET'.length) };
    if (upper.startsWith('GOAL BLOCKED')) return { kind: 'blocked', why: rest('GOAL BLOCKED'.length) };
    if (upper.startsWith('GOAL MET')) return { kind: 'met' };
  }
  return { kind: 'missing' };
}

export function nextStep(goal: string, reply: string, turnsDone: number): Step {
  const v = parseVerdict(reply);
  if (v.kind === 'met') return { kind: 'done' };
  if (v.kind === 'blocked') return { kind: 'blocked', why: v.why };
  if (turnsDone >= MAX_GOAL_TURNS) return { kind: 'out_of_turns' };
  return { kind: 'continue', prompt: continuePrompt(goal, v) };
}
