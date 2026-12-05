/**
 * Text the desktop appends to the core's system prompt for a chat turn (turn override
 * `systemPromptSuffix`). The core keeps its own default prompt; this only adds the
 * desktop-owned pieces: the right-hand panel's agent persona, the PiPi output folder and the
 * session goal, plus the recalled memories and the project core.md that sendMessagePreparation.ts computed
 * for this message (handed over through turnPromptContext).
 */
import { useChatStore } from '../../store/chatStore';
import { useSessionGoalStore } from '../../store/sessionGoalStore';
import { DEFAULT_AGENT_INSTRUCTIONS, useUIStore } from '../../store/uiStore';
import { takeTurnPromptContext } from './turnPromptContext';

// The core rejects a suffix over 16000 characters (and then the whole turn fails): the parts below sum to
// 3000 + 3000 + 4000 + 4500 + a few hundred for the headings and the folder, and a final clip guards the rest.
const PERSONA_MAX = 3000;
const GOAL_MAX = 3000;
const MEMORY_MAX = 4000;
const CORE_MD_MAX = 4500;
const PATH_MAX = 500;
const TOTAL_MAX = 15500;

export interface DesktopPromptSuffixInput {
  persona?: string;
  outputDir?: string;
  /** Prompt text of the session goal (already headed "## Session Goal"). */
  goalContext?: string;
  /** Relevant memories the desktop recalled for this message (already formatted). */
  memoryContext?: string;
  /** Content of the project's .pipi-shrimp/core.md. */
  coreMdContent?: string;
}

/** Trim, drop NUL (the core rejects it) and cut on code points so no surrogate pair is split. */
function clip(text: string | undefined, max: number): string {
  const t = (text ?? '').replace(/\u0000/g, '').trim();
  const cps = Array.from(t);
  return cps.length > max ? cps.slice(0, max).join('').trim() : t;
}

/** The built-in persona says nothing the core's own prompt does not: do not send it every turn. */
function isBuiltInPersona(persona: string): boolean {
  return Object.values(DEFAULT_AGENT_INSTRUCTIONS).some((d) => d === persona);
}

/** Pure: '' when there is nothing to say. Never longer than TOTAL_MAX characters. */
export function buildDesktopPromptSuffix(input: DesktopPromptSuffixInput): string {
  const rawPersona = clip(input.persona, PERSONA_MAX);
  const persona = isBuiltInPersona(rawPersona) ? '' : rawPersona;
  const outputDir = clip(input.outputDir, PATH_MAX);
  const goal = clip(input.goalContext, GOAL_MAX);
  const memory = clip(input.memoryContext, MEMORY_MAX);
  const coreMd = clip(input.coreMdContent, CORE_MD_MAX);
  const text = [
    persona && `## Persona\n${persona}`,
    outputDir && `## PiPi Output Folder\nSave generated deliverables under: ${outputDir}`,
    goal,
    memory && `## Relevant memories\n${memory}`,
    coreMd && `## Project notes (.pipi-shrimp/core.md)\n${coreMd}`,
  ]
    .filter(Boolean)
    .join('\n\n');
  return clip(text, TOTAL_MAX);
}

/** Gathers the inputs for one chat session from the stores. */
export function readDesktopPromptSuffix(sessionId: string, resolvedOutputDir?: string): string {
  // The caller's resolved folder wins: the store field stays unset until the folder is first resolved.
  const outputDir =
    resolvedOutputDir || useChatStore.getState().sessions.find((s) => s.id === sessionId)?.pipiOutputDir;
  const prepared = takeTurnPromptContext(sessionId);
  return buildDesktopPromptSuffix({
    persona: useUIStore.getState().agentInstructions,
    outputDir,
    goalContext: useSessionGoalStore.getState().getPromptContext(sessionId).sessionGoalBlock,
    memoryContext: prepared?.memoryContext,
    coreMdContent: prepared?.coreMdContent,
  });
}
