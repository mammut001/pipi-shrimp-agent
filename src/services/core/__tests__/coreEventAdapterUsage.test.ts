import { adaptCoreEvent } from '../coreEventAdapter';
import type { CoreEvent } from '../protocol';

const ev = (tokenUsage: unknown) =>
  ({ type: 'turn_complete', sessionId: 's', turnId: 't', tokenUsage }) as unknown as CoreEvent;

describe('turn_complete cache carry-through', () => {
  it('adds cache_read_tokens only when truthy', () => {
    const withCache = adaptCoreEvent(ev({ inputTokens: 10, outputTokens: 5, cacheReadTokens: 4 }), {});
    expect(withCache[0]).toMatchObject({ tokenUsage: { input_tokens: 10, output_tokens: 5, cache_read_tokens: 4 } });
    const zero = adaptCoreEvent(ev({ inputTokens: 10, outputTokens: 5, cacheReadTokens: 0 }), {});
    expect((zero[0] as { tokenUsage: object }).tokenUsage).toEqual({ input_tokens: 10, output_tokens: 5 });
    const none = adaptCoreEvent(ev({ inputTokens: 10, outputTokens: 5 }), {});
    expect((none[0] as { tokenUsage: object }).tokenUsage).toEqual({ input_tokens: 10, output_tokens: 5 });
  });
});
