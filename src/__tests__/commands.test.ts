import { COMMANDS, completions, helpText, parseCommand, pluginCommandDefs } from '@/lib/commands';

describe('slash commands', () => {
  it('parses names, aliases and arguments', () => {
    expect(parseCommand('/model  claude-x ')).toEqual({ name: 'model', arg: 'claude-x' });
    expect(parseCommand('/cost')).toEqual({ name: 'usage', arg: '' });
    expect(parseCommand('/clear')).toEqual({ name: 'new', arg: '' });
    expect(parseCommand('/goal tests pass and lint is clean')).toEqual({ name: 'goal', arg: 'tests pass and lint is clean' });
    expect(parseCommand('/nope x')).toEqual({ name: 'nope', arg: 'x' });
  });

  it('plain text, a lone slash and // are messages', () => {
    expect(parseCommand('hello')).toBeNull();
    expect(parseCommand('/')).toBeNull();
    expect(parseCommand('//comment')).toBeNull();
  });

  it('completes the first word: prefix matches first, then substrings', () => {
    expect(completions('/').length).toBe(COMMANDS.length);
    expect(completions('/co').map((c) => c.name)).toEqual(['compact', 'usage', 'context']); // usage via its alias /cost
    expect(completions('/ent').map((c) => c.name)).toEqual(['agents']);
    expect(completions('/goal x')).toEqual([]);
    expect(completions('hi')).toEqual([]);
  });

  it('help lists every command', () => {
    const help = helpText();
    for (const c of COMMANDS) expect(help).toContain(`/${c.name}`);
  });
});

describe('plugin commands', () => {
  const extra = pluginCommandDefs([{ name: 'browse', plugin: 'browser', description: 'Do something in the browser', argumentHint: '<task>' }]);
  it('complete and appear in /help', () => {
    expect(completions('/bro', extra).map((c) => c.name)).toEqual(['browse']);
    expect(helpText(extra)).toContain('/browse <task>');
    expect(helpText(extra)).toContain('(plugin browser)');
  });

  it('a command of a plugin that is not installed yet is listed with what sending it does', () => {
    const [def] = pluginCommandDefs([
      {
        name: 'chrome',
        plugin: 'chrome',
        description: 'Let the agent use your own Chrome ("chrome" plugin, not installed: asks first)',
        argumentHint: null,
        installed: false,
      },
    ]);
    expect(def).toEqual({ name: 'chrome', hint: undefined, desc: 'Let the agent use your own Chrome ("chrome" plugin, not installed: asks first)' });
  });
});

it('a message that starts with a path is sent, not taken for a command', () => {
  expect(parseCommand('/Users/me/notes.md explain this')).toBeNull();
  expect(parseCommand('/tmp/x.log why did it fail')).toBeNull();
  expect(parseCommand('// a comment')).toBeNull();
});
