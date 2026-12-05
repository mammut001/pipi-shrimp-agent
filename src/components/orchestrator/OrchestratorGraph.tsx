import { useMemo } from 'react';

import { t } from '@/i18n';
import { orderedWorkers, useOrchestratorStore, type OrchSession, type OrchWorker } from '@/store/orchestratorStore';
import { formatElapsed, roleTheme, statusTheme, truncate } from './orchestratorTheme';
import { useElapsed } from './useElapsed';

const W = 600;
const ROW = 88;
const TOP = 36;
const MAIN_X = 70;
const WORKER_X = 440;

function edgePath(y: number, mainY: number): string {
  const x0 = MAIN_X + 24;
  const x1 = WORKER_X - 18;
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
          {selected && <circle r={25} fill="none" stroke="#2f251a" strokeWidth={2} data-testid="orch-selected-ring" />}
          {running && (
            <circle r={20} fill="none" stroke={st.hex} strokeWidth={2} className="orch-pulse" style={{ transformBox: 'fill-box', transformOrigin: 'center' }} />
          )}
          <circle r={17} fill="#fff" stroke={role.hex} strokeWidth={2} />
          <circle r={12} fill={st.hex} fillOpacity={running ? 0.35 : 0.9} className={running ? 'orch-breathe' : undefined} />
          <text textAnchor="middle" dy="0.35em" fontSize={13} fontWeight={700} fill={running ? st.hex : '#fff'} data-testid={`orch-glyph-${w.agentId}`}>
            {st.glyph}
          </text>
        </g>
        <text y={34} textAnchor="middle" fontSize={11} fontWeight={600} fill="#2f251a">
          {roleLabel}
          {running ? ` · ${formatElapsed(elapsed)}` : ''}
        </text>
        <text y={48} textAnchor="middle" fontSize={11} fill="#57534e">
          {truncate(w.task, 28)}
        </text>
        {w.lastActivity && (
          <text key={w.lastActivity} y={62} textAnchor="middle" fontSize={10} fill="#8a8178" className="orch-fade">
            {truncate(w.lastActivity, 34)}
          </text>
        )}
      </g>
    </g>
  );
}

export function OrchestratorGraph({ session }: { session: OrchSession }) {
  const workers = useMemo(() => orderedWorkers(session), [session]);
  const selected = useOrchestratorStore((s) => s.selected);
  const select = useOrchestratorStore((s) => s.select);
  const height = TOP * 2 + (workers.length - 1) * ROW + 40;
  const mainY = TOP + ((workers.length - 1) * ROW) / 2;
  return (
    // Capped so a busy graph never squeezes the messages (and the drawer) out of the column.
    <div className="max-h-[260px] overflow-y-auto px-3 pb-2" data-testid="orch-graph">
      <svg viewBox={`0 0 ${W} ${height}`} width="100%" role="group" aria-label={t('orch.eyebrow')} className="block">
        <defs>
          <marker id="orch-arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">
            <path d="M0,0 L8,4 L0,8 z" fill="#a8a29e" />
          </marker>
          <marker id="orch-arrow-run" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto">
            <path d="M0,0 L8,4 L0,8 z" fill={statusTheme('running').hex} />
          </marker>
        </defs>
        {workers.map((w, i) => {
          const y = TOP + i * ROW;
          const d = edgePath(y, mainY);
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
          <circle r={24} fill="#2f251a" />
          <text textAnchor="middle" dy="0.35em" fontSize={18} fill="#fff" aria-hidden>
            ◎
          </text>
          <text y={40} textAnchor="middle" fontSize={11} fontWeight={600} fill="#2f251a">
            {t('orch.main')}
          </text>
        </g>
        {workers.map((w, i) => (
          <WorkerNode
            key={w.agentId}
            w={w}
            y={TOP + i * ROW}
            selected={selected?.agentId === w.agentId && selected.coreSessionId === session.coreSessionId}
            onSelect={() => select({ coreSessionId: session.coreSessionId, agentId: w.agentId })}
          />
        ))}
      </svg>
    </div>
  );
}
