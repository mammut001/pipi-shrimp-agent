import { firstPrompt, MAX_GOAL_TURNS, nextStep, parseVerdict } from '@/lib/goal';

// Same cases as the CLI's goal.rs, so both front ends read verdicts identically.
describe('goal verdicts', () => {
  it('reads the verdict from the last lines', () => {
    expect(parseVerdict('done.\nGOAL MET')).toEqual({ kind: 'met' });
    expect(parseVerdict('done.\n**GOAL MET**\n')).toEqual({ kind: 'met' });
    expect(parseVerdict('x\n`GOAL MET`')).toEqual({ kind: 'met' });
    expect(parseVerdict('tests fail\nGOAL NOT MET: 2 tests still red')).toEqual({ kind: 'not_met', rest: '2 tests still red' });
    expect(parseVerdict('goal not met - need more')).toEqual({ kind: 'not_met', rest: 'need more' });
    expect(parseVerdict('stuck\nGOAL BLOCKED: need the deploy key')).toEqual({ kind: 'blocked', why: 'need the deploy key' });
    expect(parseVerdict('all good, finished')).toEqual({ kind: 'missing' });
    expect(parseVerdict('')).toEqual({ kind: 'missing' });
  });

  it('ignores a verdict quoted earlier in the reply', () => {
    const reply = 'I will end with GOAL MET once done.\nGOAL MET is my last line only then.\na\nb\nc\nd\nstill working';
    expect(parseVerdict(reply)).toEqual({ kind: 'missing' });
  });

  it('continues until met, blocked or out of turns', () => {
    expect(nextStep('g', 'ok\nGOAL MET', 1)).toEqual({ kind: 'done' });
    expect(nextStep('g', 'GOAL BLOCKED: key', 1)).toEqual({ kind: 'blocked', why: 'key' });
    const cont = nextStep('tests pass', 'GOAL NOT MET: one red', 1);
    expect(cont.kind).toBe('continue');
    expect(cont.kind === 'continue' && cont.prompt).toContain('Status you reported: one red');
    expect(nextStep('g', 'no verdict', MAX_GOAL_TURNS)).toEqual({ kind: 'out_of_turns' });
    const missing = nextStep('g', 'no verdict', 2);
    expect(missing.kind === 'continue' && missing.prompt).toContain('had no GOAL verdict line');
  });

  it('first prompt states the goal and the verdict rule', () => {
    const p = firstPrompt('tests pass');
    expect(p.startsWith('Work until this goal is fully met:\n\ntests pass')).toBe(true);
    expect(p).toContain('`GOAL MET`');
    expect(firstPrompt('tests pass', 'fix the bug')).toContain('fix the bug\n\nYou are done when this is true:');
  });
});
