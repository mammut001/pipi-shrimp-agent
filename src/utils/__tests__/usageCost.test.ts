import { calculateRequestCost, cacheShare, cacheSavings } from '../pricing';
import { usageText, cacheLabel } from '../usageColors';
import type { ModelPricing } from '../../types/settings';

const p = { model: 'm', inputPrice: 10, outputPrice: 20 } as ModelPricing;

describe('usage cost', () => {
  it('3-arg behaviour is unchanged', () => {
    expect(calculateRequestCost(1_000_000, 1_000_000, p)).toBeCloseTo(30);
  });
  it('prices cached input at 10% by default and honours cacheReadPrice', () => {
    expect(calculateRequestCost(1_000_000, 0, p, 500_000)).toBeCloseTo(5 + 0.5);
    expect(calculateRequestCost(1_000_000, 0, { ...p, cacheReadPrice: 1 }, 1_000_000)).toBeCloseTo(1);
  });
  it('clamps cached to 0..input', () => {
    expect(calculateRequestCost(1_000_000, 0, p, 9_000_000)).toBeCloseTo(1);
    expect(calculateRequestCost(1_000_000, 0, p, -5)).toBeCloseTo(10);
  });
  it('cacheShare and cacheSavings', () => {
    expect(cacheShare(0, 5)).toBe(0);
    expect(cacheShare(100, 25)).toBe(0.25);
    expect(cacheShare(100, 500)).toBe(1);
    expect(cacheSavings(1_000_000, 1_000_000, p)).toBeCloseTo(9);
    expect(cacheSavings(1_000_000, 0, p)).toBe(0);
  });
  it('colour vocabulary', () => {
    expect(usageText.input).toContain('sky');
    expect(usageText.cached).toContain('violet');
    expect(cacheLabel('cached')).toBeTruthy();
  });
});
