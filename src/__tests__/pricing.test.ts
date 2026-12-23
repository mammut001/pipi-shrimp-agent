import { buildPriceTable, estimateCost, normalizeModelId, priceOf } from '@/lib/pricing';

describe('pricing', () => {
  const table = buildPriceTable({
    models: {
      'anthropic/claude-sonnet-4.5': { in: 3, out: 15 },
      'openai/gpt-x': { in: 1, out: 2, retired: true },
      'other/gpt-x': { in: 5, out: 6 },
      'x/free:free': { in: 0, out: 0 },
    },
  });

  it('normalises ids like the CLI', () => {
    expect(normalizeModelId('anthropic/claude-sonnet-4.5')).toBe('claude-sonnet-4-5');
    expect(normalizeModelId('claude-sonnet-4-5-20250929')).toBe('claude-sonnet-4-5');
  });

  it('matches exactly, then normalised', () => {
    expect(priceOf(table, 'anthropic/claude-sonnet-4.5')).toEqual({ input: 3, output: 15 });
    expect(priceOf(table, 'claude-sonnet-4-5-20250929')).toEqual({ input: 3, output: 15 });
    expect(priceOf(table, 'gpt-x')).toEqual({ input: 1, output: 2 });
    expect(priceOf(table, 'unknown')).toBeNull();
    expect(priceOf(table, null)).toBeNull();
  });

  it('bills cache reads at a tenth of the input price', () => {
    const cost = estimateCost({ input: 3, output: 15 }, { input: 1_000_000, cached: 500_000, output: 100_000 });
    expect(cost).toBeCloseTo(1.5 + 0.15 + 1.5);
    expect(estimateCost(null, { input: 1, cached: 0, output: 1 })).toBeNull();
  });

  it('uses the published cache prices, and bills one-hour writes at twice the input price', () => {
    const t = buildPriceTable({ models: { a: { in: 4, out: 20, cache_read: 0.2, cache_write: 5 }, b: { in: 4, out: 20, cache_read: 0, cache_write: 0 } } });
    const usage = { input: 4_000_000, output: 0, cached: 1_000_000, cacheWrite: 2_000_000, cacheWrite1h: 1_000_000 };
    // 1M plain + 1M read + 1M five-minute write + 1M one-hour write
    expect(estimateCost(priceOf(t, 'a'), usage)).toBeCloseTo(4 + 0.2 + 5 + 8);
    expect(estimateCost(priceOf(t, 'b'), usage)).toBeCloseTo(4 + 0.4 + 5 + 8);
    expect(priceOf(t, 'b')).toEqual({ input: 4, output: 20 });
  });

  it('never counts more cached and written tokens than there are input tokens', () => {
    const usage = { input: 1_000_000, output: 0, cached: 800_000, cacheWrite: 900_000, cacheWrite1h: 900_000 };
    expect(estimateCost({ input: 1, output: 1 }, usage)).toBeCloseTo(0.08 + 0.4);
  });
});
