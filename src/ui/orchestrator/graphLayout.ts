/**
 * Pure geometry for the orchestrator graph in the ~330px right panel: drawn 1:1 (never scaled up),
 * variable row heights, main node centred, scroll centring.
 */

/** viewBox width: the right panel is ~320-360px wide, so units are pixels. */
export const GRAPH_W = 330;
export const LIVE_ROW = 46;
export const GHOST_ROW = 28;
export const PAD_TOP = 4;
export const PAD_BOTTOM = 4;
/** Keeps the 'main' label (under its node) inside the box when there are very few rows. */
export const MIN_HEIGHT = 84;
/** Node centre sits mid-row (circle left, two text lines to its right). */
export const LIVE_CENTER = LIVE_ROW / 2;
export const GHOST_CENTER = GHOST_ROW / 2;
export const MAIN_X = 28;
export const WORKER_X = 150;
export const GHOST_X = 150;
/** Max height (px) of the scrolling strip. */
export const GRAPH_CAP = 320;

export type RowKind = 'live' | 'ghost';

export interface GraphLayout {
  /** Node centre y per row. */
  ys: number[];
  height: number;
  mainY: number;
}

export function computeLayout(kinds: RowKind[]): GraphLayout {
  const natural = PAD_TOP + PAD_BOTTOM + kinds.reduce((sum, k) => sum + (k === 'ghost' ? GHOST_ROW : LIVE_ROW), 0);
  const height = Math.max(natural, MIN_HEIGHT);
  const ys: number[] = [];
  let top = PAD_TOP + (height - natural) / 2;
  for (const k of kinds) {
    ys.push(top + (k === 'ghost' ? GHOST_CENTER : LIVE_CENTER));
    top += k === 'ghost' ? GHOST_ROW : LIVE_ROW;
  }
  return { ys, height, mainY: height / 2 };
}

/** scrollTop that puts mainY (SVG units) in the middle of the visible area, clamped; 0 if nothing overflows. */
export function centerScrollTop(mainY: number, scale: number, clientHeight: number, scrollHeight: number): number {
  const max = Math.max(0, scrollHeight - clientHeight);
  if (max === 0) return 0;
  return Math.min(max, Math.max(0, mainY * scale - clientHeight / 2));
}
