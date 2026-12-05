import { t } from '@/i18n';
import type { Slot } from '@/store/orchestratorStore';
import { roleTheme, truncate } from './orchestratorTheme';

/** A standby slot: same hue as its role but dim, dashed and marked with ○ (never colour alone). */
export function GhostNode({
  slot,
  x,
  y,
  open,
  onToggle,
}: {
  slot: Slot;
  x: number;
  y: number;
  open: boolean;
  onToggle: () => void;
}) {
  const role = roleTheme(slot.role);
  const name = truncate(slot.profile ?? t(`orch.role.${slot.role}` as 'orch.role.general'), 24);
  const model = slot.model ? truncate(slot.model, 28) : t('orch.inherit');
  const shortName = truncate(name, 12);
  const shortModel = truncate(model, 16);
  return (
    <g
      role="button"
      tabIndex={0}
      aria-label={t('orch.ghostLabel', { name, model })}
      aria-expanded={open}
      data-testid={`orch-ghost-${slot.key}`}
      className="orch-node cursor-pointer"
      onClick={onToggle}
      onKeyDown={(e) => {
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          onToggle();
        }
      }}
    >
      <g transform={`translate(${x},${y})`}>
        <circle r={9} fill="#fff" stroke={role.hex} strokeOpacity={0.5} strokeWidth={1.4} strokeDasharray="3 2.5" />
        <text textAnchor="middle" dy="0.35em" fontSize={10} fill={role.hex} fillOpacity={0.6} aria-hidden>
          ○
        </text>
        <text x={16} dy="0.35em" fontSize={10.5} fill="#8a8178">
          <tspan fontWeight={600}>{shortName}</tspan>
          <tspan dx={6} fill="#a8a29e">{shortModel}</tspan>
        </text>
      </g>
    </g>
  );
}
