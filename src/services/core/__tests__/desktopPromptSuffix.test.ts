import { DEFAULT_AGENT_INSTRUCTIONS } from '../../../store/uiStore';
import { buildDesktopPromptSuffix, readDesktopPromptSuffix } from '../desktopPromptSuffix';
import { setTurnPromptContext } from '../turnPromptContext';

describe('buildDesktopPromptSuffix', () => {
  it('is empty when there is nothing to say', () => {
    expect(buildDesktopPromptSuffix({})).toBe('');
    expect(buildDesktopPromptSuffix({ persona: '  ', outputDir: '', goalContext: '\n' })).toBe('');
  });

  it('formats each part on its own', () => {
    expect(buildDesktopPromptSuffix({ persona: ' Be terse ' })).toBe('## Persona\nBe terse');
    expect(buildDesktopPromptSuffix({ outputDir: '/tmp/out' })).toContain('## PiPi Output Folder\n');
    expect(buildDesktopPromptSuffix({ outputDir: '/tmp/out' })).toContain('/tmp/out');
    expect(buildDesktopPromptSuffix({ goalContext: '## Session Goal\n\nShip it' })).toBe('## Session Goal\n\nShip it');
  });

  it('joins parts with a blank line, persona first, goal last', () => {
    const s = buildDesktopPromptSuffix({ persona: 'P', outputDir: '/o', goalContext: 'G' });
    expect(s.startsWith('## Persona\nP\n\n## PiPi Output Folder')).toBe(true);
    expect(s.endsWith('\n\nG')).toBe(true);
  });

  it('clips each part to its own maximum', () => {
    const s = buildDesktopPromptSuffix({
      persona: 'a'.repeat(9000),
      goalContext: 'g'.repeat(9000),
      memoryContext: 'm'.repeat(9000),
      coreMdContent: 'c'.repeat(9000),
    });
    expect(s).toBe(
      `## Persona\n${'a'.repeat(3000)}\n\n${'g'.repeat(3000)}\n\n## Relevant memories\n${'m'.repeat(4000)}\n\n## Project notes (.pipi-shrimp/core.md)\n${'c'.repeat(4500)}`,
    );
  });

  it('does not send the built-in persona, but sends an edited one', () => {
    const builtIn = Object.values(DEFAULT_AGENT_INSTRUCTIONS)[0];
    expect(buildDesktopPromptSuffix({ persona: builtIn })).toBe('');
    expect(buildDesktopPromptSuffix({ persona: `${builtIn} Answer in French.` })).toContain('Answer in French.');
  });

  it('cuts on code points (no split surrogate pair) and drops NUL', () => {
    const emoji = '\u{1F600}';
    const out = buildDesktopPromptSuffix({ persona: `${'a'.repeat(3999)}${emoji}${emoji}` });
    expect(out).not.toMatch(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/);
    expect(buildDesktopPromptSuffix({ persona: 'be\u0000nice' })).toContain('benice');
    expect(buildDesktopPromptSuffix({ persona: 'be\u0000nice' })).not.toContain('\u0000');
  });

  it('the output folder the caller resolved wins over the unset store field', () => {
    expect(readDesktopPromptSuffix('no-such-session', '/out/dir')).toContain('/out/dir');
  });

  it('adds the recalled memories and the project notes under their own headings', () => {
    const out = buildDesktopPromptSuffix({ memoryContext: 'likes tabs', coreMdContent: '# Project\nuses pnpm' });
    expect(out).toContain('## Relevant memories\nlikes tabs');
    expect(out).toContain('## Project notes (.pipi-shrimp/core.md)\n# Project');
  });

  it('never exceeds the core limit, even with every part at its maximum in Chinese', () => {
    const zh = '中'.repeat(20000);
    const out = buildDesktopPromptSuffix({
      persona: zh,
      outputDir: '/o'.repeat(900),
      goalContext: zh,
      memoryContext: zh,
      coreMdContent: zh,
    });
    expect(Array.from(out).length).toBeLessThanOrEqual(15500); // the core refuses more than 16000 characters
    expect(Array.from(out).length).toBeGreaterThan(10000);
  });

  it('the memory and core.md prepared for a message are used once, by that session only', () => {
    setTurnPromptContext('s-a', { memoryContext: 'M-A', coreMdContent: 'C-A' });
    expect(readDesktopPromptSuffix('s-b')).not.toContain('M-A');
    const first = readDesktopPromptSuffix('s-a');
    expect(first).toContain('M-A');
    expect(first).toContain('C-A');
    expect(readDesktopPromptSuffix('s-a')).not.toContain('M-A'); // taken: a later turn does not reuse it
  });
});
