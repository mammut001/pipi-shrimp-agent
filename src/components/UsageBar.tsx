import { usageBg } from '@/utils/usageColors';

interface UsageBarProps {
  input: number;
  output: number;
  /** Subset of input served from cache. */
  cached?: number;
  className?: string;
}

/** Thin stacked bar: uncached input (sky), cached (violet), output (emerald). */
export function UsageBar({ input, output, cached = 0, className = '' }: UsageBarProps) {
  const cachedPart = Math.min(Math.max(cached, 0), Math.max(input, 0));
  const parts = [
    { key: 'input', value: Math.max(input, 0) - cachedPart, bg: usageBg.input },
    { key: 'cached', value: cachedPart, bg: usageBg.cached },
    { key: 'output', value: Math.max(output, 0), bg: usageBg.output },
  ];
  const total = parts.reduce((sum, p) => sum + p.value, 0);
  const label = `input ${input.toLocaleString()}, cached ${cachedPart.toLocaleString()}, output ${output.toLocaleString()}`;
  return (
    <div
      role="img"
      aria-label={label}
      title={label}
      className={`flex h-1.5 w-full overflow-hidden rounded-full bg-gray-100 ${className}`}
    >
      {total > 0 &&
        parts
          .filter((p) => p.value > 0)
          .map((p) => (
            <div
              key={p.key}
              data-segment={p.key}
              className={p.bg}
              style={{ width: `${(p.value / total) * 100}%` }}
            />
          ))}
    </div>
  );
}

export default UsageBar;
