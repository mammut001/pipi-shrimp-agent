import { DEFAULT_AGENT_INSTRUCTIONS } from '../../../store/uiStore';
import { buildDesktopPromptSuffix, readDesktopPromptSuffix } from '../desktopPromptSuffix';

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

  it('clips each part to 4000 chars', () => {
    const s = buildDesktopPromptSuffix({ persona: 'a'.repeat(9000), goalContext: 'g'.repeat(9000) });
    expect(s).toBe(`## Persona\n${'a'.repeat(4000)}\n\n${'g'.repeat(4000)}`);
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
});
