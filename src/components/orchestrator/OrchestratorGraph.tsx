import { useLayoutEffect, useMemo, useRef, useState } from 'react';

import { t } from '@/i18n';
import { buildSlots, mergeSlots, orderedWorkers, showsGhosts, useOrchestratorStore, type OrchSession, type OrchWorker } from '@/store/orchestratorStore';
import { GhostNode } from './GhostNode';
import { centerScrollTop, computeLayout, GHOST_X, GRAPH_CAP, GRAPH_W as W, MAIN_X, WORKER_X } from './graphLayout';
import { formatElapsed, roleTheme, statusTheme, truncate } from './orchestratorTheme';
import { useElapsed } from './useElapsed';

function edgePath(y: number, mainY: number, toX: number, gap: number): string {
  const x0 = MAIN_X + 22;
  const x1 = toX - gap;
  const mid = (x0 + x1) / 2;
  return `M${x0},${mainY} C${mid},${mainY} ${mid},${y} ${x1},${y}`;
}

function WorkerNode({
  w,
  y,
  selected,
  onSelect,
}: {
  w: OrchWorker;
  y: number;
  selected: boolean;
  onSelect: () => void;
}) {
  const st = statusTheme(w.status);
  const role = roleTheme(w.role);
  const elapsed = useElapsed(w);
  const running = w.status === 'running';
  const roleLabel = w.profile ? truncate(w.profile, 24) : t(`orch.role.${w.role}` as 'orch.role.general');
  const statusLabel = t(`orch.status.${w.status}` as 'orch.status.done');
  const detail = (running && w.lastActivity) || w.task;
  return (
    <g
      role="button"
      tabIndex={0}
      aria-label={t('orch.nodeLabel', { role: roleLabel, status: statusLabel, task: w.task })}
      aria-pressed={selected}
      data-testid={`orch-node-${w.agentId}`}
      data-status={w.status}
      data-selected={selected ? 'true' : 'false'}
      className={`orch-node orch-node-${w.status} cursor-pointer`}
      onClick={onSelect}
      onKeyDown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          onSelect();
        }
      }}
    >
      <title>{w.profile ? `${w.profile} (${t(`orch.role.${w.role}` as 'orch.role.general')}): ${w.task}` : w.task}</title>
      <g transform={`translate(${WORKER_X},${y})`}>
        <g className="orch-pop" style={{ transformBox: 'fill-box', transformOrigin: 'center' }}>
          {selected && <circle r={19} fill="none" stroke="#2f251a" strokeWidth={2} data-testid="orch-selected-ring" />}
          {running && (
            <circle r={16} fill="none" stroke={st.hex} strokeWidth={2} className="orch-pulse" style={{ transformBox: 'fill-box', transformOrigin: 'center' }} />
          )}
          <circle r={14} fill="#fff" stroke={role.hex} strokeWidth={2} />
          <circle r={10} fill={st.hex} fillOpacity={running ? 0.35 : 0.9} className={running ? 'orch-breathe' : undefined} />
          <text textAnchor="middle" dy="0.35em" fontSize={11} fontWeight={700} fill={running ? st.hex : '#fff'} data-testid={`orch-glyph-${w.agentId}`}>
            {st.glyph}
          </text>
        </g>
        <text x={24} y={-2} fontSize={11} fontWeight={600} fill="#2f251a">
          {truncate(roleLabel, 14)}
          {running ? ` · ${formatElapsed(elapsed)}` : ''}
        </text>
        <text key={detail} x={24} y={11} fontSize={10} fill="#8a8178" className="orch-fade">
          {truncate(detail, 28)}
        </text>
      </g>
    </g>
  );
}

export function OrchestratorGraph({ session }: { session: OrchSession | null }) {
  const config = useOrchestratorStore((s) => s.orchestratorConfig);
  const mode = useOrchestratorStore((s) => s.mode);
  const selected = useOrchestratorStore((s) => s.selected);
  const select = useOrchestratorStore((s) => s.select);
  const [openSlot, setOpenSlot] = useState<string | null>(null);
  const nodes = useMemo(
    () => mergeSlots(showsGhosts(mode, config) ? buildSlots(config) : [], orderedWorkers(session)),
    [mode, config, session],
  );
  const { ys, height, mainY } = useMemo(() => computeLayout(nodes.map((n) => n.kind)), [nodes]);
  const nodeY = (i: number) => ys[i];
  const scrollRef = useRef<HTMLDivElement>(null);
  const svgRef = useRef<SVGSVGElement>(null);
  // Re-centre on the main node only when the row set changes, never while the user scrolls.
  const rowSig = nodes.map((n) => (n.kind === 'ghost' ? `g:${n.slot.key}` : `l:${n.worker.agentId}`)).join('|');
  useLayoutEffect(() => {
    const el = scrollRef.current;
    const svg = svgRef.current;
    if (!el || !svg) return;
    const w = svg.getBoundingClientRect().width || W;
    el.scrollTop = centerScrollTop(mainY, w / W, el.clientHeight, el.scrollHeight);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rowSig]);
  const idle = nodes.every((n) => n.kind === 'ghost');
  const open = nodes.find((n) => n.kind === 'ghost' && n.slot.key === openSlot);
  return (
    // Capped so a busy graph scrolls instead of growing the panel.
    <div ref={scrollRef} style={{ maxHeight: GRAPH_CAP }} className="overflow-y-auto px-2 pb-2" data-testid="orch-graph" data-idle={idle ? 'true' : 'false'}>
      {/* Drawn 1:1 and centred: shrinks to a narrow container but never scales up in a wide one. */}
      <svg ref={svgRef} viewBox={`0 0 ${W} ${height}`} width={W} style={{ maxWidth: '100%', height: 'auto' }} role="group" aria-label={t('orch.eyebrow')} className="mx-auto block">
        <defs>
          <marker id="orch-arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">
            <path d="M0,0 L8,4 L0,8 z" fill="#a8a29e" />
          </marker>
          <marker id="orch-arrow-run" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">
            <path d="M0,0 L8,4 L0,8 z" fill={statusTheme('running').hex} />
          </marker>
        </defs>
        {nodes.map((n, i) => {
          const d = n.kind === 'ghost' ? edgePath(nodeY(i), mainY, GHOST_X, 13) : edgePath(nodeY(i), mainY, WORKER_X, 18);
          if (n.kind === 'ghost') {
            return (
              <path key={`edge-ghost-${n.slot.key}`} d={d} fill="none" stroke="#d6d3d1" strokeWidth={1.4} strokeDasharray="4 4" data-testid={`orch-edge-ghost-${n.slot.key}`} />
            );
          }
          const w = n.worker;
          const hex = statusTheme(w.status).hex;
          return (
            <g key={`edge-${w.agentId}`} data-testid={`orch-edge-${w.agentId}`} data-status={w.status}>
              <path d={d} pathLength={1} fill="none" stroke={w.status === 'running' ? hex : '#d6d3d1'} strokeWidth={1.8} markerEnd={w.status === 'running' ? 'url(#orch-arrow-run)' : 'url(#orch-arrow)'} className="orch-draw" />
              {w.status === 'running' && (
                <path d={d} fill="none" stroke={hex} strokeWidth={2} strokeDasharray="6 8" className="orch-flow" />
              )}
            </g>
          );
        })}
        <g transform={`translate(${MAIN_X},${mainY})`} data-testid="orch-main">
          <circle r={20} fill="#2f251a" />
          <text textAnchor="middle" dy="0.35em" fontSize={15} fill="#fff" aria-hidden>
            ◎
          </text>
          <text y={34} textAnchor="middle" fontSize={10} fontWeight={600} fill="#2f251a">
            {t('orch.main')}
          </text>
        </g>
        {nodes.map((n, i) =>
          n.kind === 'ghost' ? (
            <GhostNode
              key={`ghost-${n.slot.key}`}
              slot={n.slot}
              x={GHOST_X}
              y={nodeY(i)}
              open={openSlot === n.slot.key}
              onToggle={() => setOpenSlot((cur) => (cur === n.slot.key ? null : n.slot.key))}
            />
          ) : (
            <WorkerNode
              key={n.worker.agentId}
              w={n.worker}
              y={nodeY(i)}
              selected={!!session && selected?.agentId === n.worker.agentId && selected.coreSessionId === session.coreSessionId}
              onSelect={() => session && select({ coreSessionId: session.coreSessionId, agentId: n.worker.agentId })}
            />
          ),
        )}
      </svg>
      {open && open.kind === 'ghost' && (
        <div className="mt-1 rounded-md bg-[#f7f7f5] px-2 py-1 text-[11px] text-[#57534e]" data-testid="orch-slot-popover">
          <p>
            {t('orch.slotModel', {
              name: truncate(open.slot.profile ?? t(`orch.role.${open.slot.role}` as 'orch.role.general'), 24),
              model: open.slot.model ? truncate(open.slot.model, 40) : t('orch.inherit'),
            })}
          </p>
          <p className="text-[#8a8178]">{t('orch.slotHint')}</p>
        </div>
      )}
    </div>
  );
}
