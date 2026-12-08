//! Model price lookup used for orchestrator cost accounting.

use pipishrimp_protocol::TokenUsage;
use std::collections::HashMap;

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub output_per_million: f64,
    /// Input served from the provider's prompt cache. `None` = not known (billed as plain input).
    pub cache_read_per_million: Option<f64>,
    /// Input written to the prompt cache. `None` = not known (billed as plain input).
    pub cache_write_per_million: Option<f64>,
}

impl ModelPrice {
    pub fn new(input_per_million: f64, output_per_million: f64) -> Self {
        Self {
            input_per_million,
            output_per_million,
            cache_read_per_million: None,
            cache_write_per_million: None,
        }
    }

    pub fn with_cache(mut self, read: f64, write: f64) -> Self {
        self.cache_read_per_million = Some(read);
        self.cache_write_per_million = Some(write);
        self
    }

    /// All input at the plain input price. Only right when no cache is involved; prefer
    /// [`usage_cost_usd`](Self::usage_cost_usd).
    pub fn cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        (input_tokens as f64 * self.input_per_million
            + output_tokens as f64 * self.output_per_million)
            / 1_000_000.0
    }

    /// Cost of one usage record, each class at its own price: plain input, cache reads, cache
    /// writes and output. `input_tokens` is the whole prompt (cache reads and writes included).
    pub fn usage_cost_usd(&self, u: &TokenUsage) -> f64 {
        let read = u.cache_read_tokens.min(u.input_tokens);
        let write = u.cache_write_tokens.min(u.input_tokens - read);
        let plain = u.input_tokens - read - write;
        // One-hour writes cost twice the input price; the rest is the five-minute write price.
        let write_1h = u.cache_write_1h_tokens.min(write);
        let write = write - write_1h;
        let per = |n: u64, price: f64| n as f64 * price;
        (per(plain, self.input_per_million)
            + per(
                read,
                self.cache_read_per_million
                    .unwrap_or(self.input_per_million),
            )
            + per(
                write,
                self.cache_write_per_million
                    .unwrap_or(self.input_per_million),
            )
            + per(write_1h, self.input_per_million * 2.0)
            + per(u.output_tokens, self.output_per_million))
            / 1_000_000.0
    }
}

/// Price by model id. `None` = unknown model (costs are then reported as unknown,
/// never as zero).
pub trait PricingProvider: Send + Sync {
    fn price(&self, model: &str) -> Option<ModelPrice>;
}

/// Fixed table, for tests and dry runs.
#[derive(Debug, Clone, Default)]
pub struct StaticPricing(pub HashMap<String, ModelPrice>);

impl StaticPricing {
    pub fn new(entries: &[(&str, f64, f64)]) -> Self {
        Self(
            entries
                .iter()
                .map(|(m, i, o)| (m.to_string(), ModelPrice::new(*i, *o)))
                .collect(),
        )
    }
}

impl PricingProvider for StaticPricing {
    fn price(&self, model: &str) -> Option<ModelPrice> {
        self.0.get(model).copied()
    }
}

#[cfg(test)]
mod usage_cost_tests {
    use super::*;

    fn usage(input: u64, read: u64, write: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: read,
            cache_write_tokens: write,
            model: None,
            cache_write_1h_tokens: 0,
            context_tokens: 0,
            context_window: 0,
        }
    }

    #[test]
    fn each_class_is_billed_at_its_own_price() {
        // Sonnet-like: $2 in, $10 out, $0.1 cache read, $2.5 cache write per million.
        let p = ModelPrice::new(2.0, 10.0).with_cache(0.1, 2.5);
        // 1M prompt = 400k plain + 500k read + 100k write; 100k output
        let c = p.usage_cost_usd(&usage(1_000_000, 500_000, 100_000, 100_000));
        let want = 0.4 * 2.0 + 0.5 * 0.1 + 0.1 * 2.5 + 0.1 * 10.0;
        assert!((c - want).abs() < 1e-9, "{c} vs {want}");
        // the old all-at-input-price figure was higher (3.0 against 2.1 here)
        assert!(p.cost_usd(1_000_000, 100_000) > c);
    }

    #[test]
    fn unknown_cache_prices_fall_back_to_the_input_price() {
        let p = ModelPrice::new(2.0, 10.0);
        let c = p.usage_cost_usd(&usage(1_000_000, 900_000, 50_000, 0));
        assert!((c - 2.0).abs() < 1e-9, "{c}");
    }

    #[test]
    fn inconsistent_counts_never_underflow() {
        let p = ModelPrice::new(1.0, 1.0).with_cache(0.1, 1.25);
        // reads larger than the prompt, writes larger than what is left
        let c = p.usage_cost_usd(&usage(100, 500, 500, 0));
        assert!(c.is_finite() && c >= 0.0);
    }
}
