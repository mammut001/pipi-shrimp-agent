/**
 * Text the desktop appends to the core's system prompt for a chat turn (turn override
 * `systemPromptSuffix`). The core keeps its own default prompt; this only adds the
 * desktop-owned pieces: the right-hand panel's agent persona, the PiPi output folder and the
 * session goal. Memory context and the project core.md are computed inside
 * sendMessagePreparation.ts and are NOT forwarded yet.
 */
import { useChatStore } from '../../store/chatStore';
import { useSessionGoalStore } from '../../store/sessionGoalStore';
import { DEFAULT_AGENT_INSTRUCTIONS, useUIStore } from '../../store/uiStore';

const PART_MAX_CHARS = 4000;

export interface DesktopPromptSuffixInput {
  persona?: string;
  outputDir?: string;
  /** Prompt text of the session goal (already headed "## Session Goal"). */
  goalContext?: string;
}

/** Trim, drop NUL (the core rejects it) and cut on code points so no surrogate pair is split. */
function clip(text: string | undefined): string {
  const t = (text ?? '').replace(/\u0000/g, '').trim();
  const cps = Array.from(t);
  return cps.length > PART_MAX_CHARS ? cps.slice(0, PART_MAX_CHARS).join('').trim() : t;
}

/** The built-in persona says nothing the core's own prompt does not: do not send it every turn. */
function isBuiltInPersona(persona: string): boolean {
  return Object.values(DEFAULT_AGENT_INSTRUCTIONS).some((d) => d === persona);
}

/** Pure: '' when there is nothing to say. */
export function buildDesktopPromptSuffix(input: DesktopPromptSuffixInput): string {
  const rawPersona = clip(input.persona);
  const persona = isBuiltInPersona(rawPersona) ? '' : rawPersona;
  const outputDir = clip(input.outputDir);
  const goal = clip(input.goalContext);
  return [
    persona && `## Persona\n${persona}`,
    outputDir && `## PiPi Output Folder\nSave generated deliverables under: ${outputDir}`,
    goal,
  ]
    .filter(Boolean)
    .join('\n\n');
}

/** Gathers the inputs for one chat session from the stores. */
export function readDesktopPromptSuffix(sessionId: string, resolvedOutputDir?: string): string {
  // The caller's resolved folder wins: the store field stays unset until the folder is first resolved.
  const outputDir =
    resolvedOutputDir || useChatStore.getState().sessions.find((s) => s.id === sessionId)?.pipiOutputDir;
  return buildDesktopPromptSuffix({
    persona: useUIStore.getState().agentInstructions,
    outputDir,
    goalContext: useSessionGoalStore.getState().getPromptContext(sessionId).sessionGoalBlock,
  });
}
