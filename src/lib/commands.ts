/**
 * Slash commands: the CLI's (`tui/commands.rs`) minus the terminal-only ones (`/mouse`, `/quit`,
 * `/research`, `/sessions`: the sidebar lists the sessions). Pure data and parsing.
 */
export interface CommandDef {
  name: string;
  aliases?: string[];
  hint?: string;
  desc: string;
  /** Fixed argument choices for the completion popup. */
  choices?: string[];
}

export const COMMANDS: CommandDef[] = [
  { name: 'help', aliases: ['?'], desc: 'show the commands' },
  { name: 'new', aliases: ['clear'], desc: 'start a fresh session in this folder' },
  { name: 'resume', hint: '<id>', desc: 'resume a saved session' },
  { name: 'rename', hint: '<title>', desc: 'rename the current session' },
  { name: 'model', hint: '[id]', desc: 'show or switch the model (saved as your default)' },
  { name: 'goal', hint: '[condition|clear]', desc: 'keep working until a condition holds (checks itself, at most 20 turns)', choices: ['clear'] },
  { name: 'compact', hint: '[focus]', desc: 'summarise older context now' },
  { name: 'usage', aliases: ['cost'], desc: 'tokens and estimated cost of this session' },
  { name: 'context', desc: 'list loaded AGENTS.md / CLAUDE.md files' },
  { name: 'plugins', desc: 'list installed plugins' },
  { name: 'orchestrate', aliases: ['orchestrator'], hint: '[on|off|status]', desc: 'delegate work to parallel worker agents', choices: ['on', 'off', 'status'] },
  { name: 'agents', desc: 'show/hide the agents panel' },
  { name: 'provider', desc: 'how to change the provider / API key' },
  { name: 'retry', desc: 'reconnect with the saved provider / key' },
];

export interface ParsedCommand {
  name: string;
  arg: string;
}

/** `/model  gpt-x` -> {name: 'model', arg: 'gpt-x'}; unknown names keep their typed name; not a command -> null. */
export function parseCommand(input: string): ParsedCommand | null {
  const t = input.trim();
  if (!t.startsWith('/') || t.startsWith('//')) return null;
  const [word, ...rest] = t.slice(1).split(/\s+/);
  if (!word) return null;
  const def = COMMANDS.find((c) => c.name === word || c.aliases?.includes(word));
  return { name: def?.name ?? word, arg: rest.join(' ').trim() };
}

/** Completion candidates for what is typed so far (only while the first word is being typed). */
export function completions(input: string): CommandDef[] {
  if (!input.startsWith('/') || /\s/.test(input)) return [];
  const q = input.slice(1).toLowerCase();
  const starts = COMMANDS.filter((c) => c.name.startsWith(q) || c.aliases?.some((a) => a.startsWith(q)));
  const contains = COMMANDS.filter((c) => !starts.includes(c) && c.name.includes(q));
  return [...starts, ...contains];
}

export function helpText(): string {
  const w = Math.max(...COMMANDS.map((c) => `/${c.name}${c.hint ? ` ${c.hint}` : ''}`.length));
  return COMMANDS.map((c) => {
    const head = `/${c.name}${c.hint ? ` ${c.hint}` : ''}`;
    return `${head.padEnd(w + 2)}${c.desc}`;
  }).join('\n');
}
