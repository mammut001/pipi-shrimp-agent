/**
 * Cost estimate like the CLI's `/usage`: list price per million tokens, cache reads at a tenth of
 * the input price. Model ids are matched exactly, then normalised (provider prefix and a trailing
 * 8-digit date dropped, dots as dashes), as in `pipishrimp-runtime/src/pricing.rs`.
 */
export interface Price {
  input: number;
  output: number;
}

export type PriceTable = Map<string, Price>;

export function normalizeModelId(id: string): string {
  const lower = id.trim().toLowerCase();
  const base = (lower.split('/').pop() ?? lower).replace(/\./g, '-');
  const m = /^(.*)-(\d{8})$/.exec(base);
  return m ? m[1] : base;
}

/** From the engine's table JSON (`{models: {id: {in, out, retired?}}}`). */
export function buildPriceTable(json: unknown): PriceTable {
  const table: PriceTable = new Map();
  const models = (json as { models?: Record<string, { in?: number; out?: number; retired?: boolean }> } | null)?.models;
  if (!models) return table;
  const normalized = new Map<string, Price>();
  for (const [id, p] of Object.entries(models)) {
    if (typeof p?.in !== 'number' || typeof p?.out !== 'number') continue;
    const price = { input: p.in, output: p.out };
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
  usage: { input: number; output: number; cached: number },
): number | null {
  if (!price) return null;
  const cached = Math.min(usage.cached, usage.input);
  const fresh = usage.input - cached;
  return (fresh * price.input + cached * price.input * 0.1 + usage.output * price.output) / 1_000_000;
}
