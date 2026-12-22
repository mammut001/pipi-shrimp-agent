/**
 * Cost estimate like the CLI's `/usage` (`cost_since_price` in `tui/state.rs`): list price per
 * million tokens; without a published cache price, reads cost a tenth of the input price and writes
 * 1.25 times it; one-hour writes cost twice the input price. Model ids are matched exactly, then normalised (provider prefix and a trailing
 * 8-digit date dropped, dots as dashes), as in `pipishrimp-runtime/src/pricing.rs`.
 */
export interface Price {
  input: number;
  output: number;
  /** Absent when not published. */
  cacheRead?: number;
  cacheWrite?: number;
}

export type PriceTable = Map<string, Price>;

export function normalizeModelId(id: string): string {
  const lower = id.trim().toLowerCase();
  const base = (lower.split('/').pop() ?? lower).replace(/\./g, '-');
  const m = /^(.*)-(\d{8})$/.exec(base);
  return m ? m[1] : base;
}

interface TableEntry {
  in?: number;
  out?: number;
  cache_read?: number;
  cache_write?: number;
  retired?: boolean;
}

/** From the engine's table JSON (`{models: {id: {in, out, cache_read?, cache_write?, retired?}}}`). */
export function buildPriceTable(json: unknown): PriceTable {
  const table: PriceTable = new Map();
  const models = (json as { models?: Record<string, TableEntry> } | null)?.models;
  if (!models) return table;
  const normalized = new Map<string, Price>();
  for (const [id, p] of Object.entries(models)) {
    if (typeof p?.in !== 'number' || typeof p?.out !== 'number') continue;
    const price: Price = { input: p.in, output: p.out };
    // The table stores 0 for "not published": unknown, not free.
    if (p.cache_read) price.cacheRead = p.cache_read;
    if (p.cache_write) price.cacheWrite = p.cache_write;
    table.set(id.toLowerCase(), price);
    if (id.includes(':')) continue;
    const key = normalizeModelId(id);
    if (p.retired && normalized.has(key)) continue;
    if (!normalized.has(key)) normalized.set(key, price);
  }
  for (const [k, v] of normalized) table.set(`~${k}`, v);
  return table;
}

export function priceOf(table: PriceTable, model: string | null | undefined): Price | null {
  if (!model) return null;
  return table.get(model.trim().toLowerCase()) ?? table.get(`~${normalizeModelId(model)}`) ?? null;
}

export function estimateCost(
  price: Price | null,
  usage: { input: number; output: number; cached: number; cacheWrite?: number; cacheWrite1h?: number },
): number | null {
  if (!price) return null;
  const read = Math.min(usage.cached, usage.input);
  const written = Math.min(usage.cacheWrite ?? 0, usage.input - read);
  const written1h = Math.min(usage.cacheWrite1h ?? 0, written);
  const plain = usage.input - read - written;
  return (
    (plain * price.input +
      read * (price.cacheRead ?? price.input * 0.1) +
      (written - written1h) * (price.cacheWrite ?? price.input * 1.25) +
      written1h * price.input * 2 +
      usage.output * price.output) /
    1_000_000
  );
}
