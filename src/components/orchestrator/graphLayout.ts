/** Pure geometry for the orchestrator graph: variable row heights, main node centred, scroll centring. */

export const GRAPH_W = 600;
export const LIVE_ROW = 88;
export const GHOST_ROW = 40;
export const PAD_TOP = 4;
export const PAD_BOTTOM = 8;
/** Where the node centre sits inside a live row (ring above, three text lines below). */
export const LIVE_CENTER = 32;
export const GHOST_CENTER = GHOST_ROW / 2;
export const MAIN_X = 70;
export const WORKER_X = 440;
export const GHOST_X = 400;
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
  const ys: number[] = [];
  let top = PAD_TOP;
  for (const k of kinds) {
    const h = k === 'ghost' ? GHOST_ROW : LIVE_ROW;
    ys.push(top + (k === 'ghost' ? GHOST_CENTER : LIVE_CENTER));
    top += h;
  }
  const height = top + PAD_BOTTOM;
  return { ys, height, mainY: height / 2 };
}

/** scrollTop that puts mainY (SVG units) in the middle of the visible area, clamped; 0 if nothing overflows. */
export function centerScrollTop(mainY: number, scale: number, clientHeight: number, scrollHeight: number): number {
  const max = Math.max(0, scrollHeight - clientHeight);
  if (max === 0) return 0;
  return Math.min(max, Math.max(0, mainY * scale - clientHeight / 2));
}
