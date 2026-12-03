//! Model price lookup used for orchestrator cost accounting.

use std::collections::HashMap;

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub output_per_million: f64,
}

impl ModelPrice {
    pub fn cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        (input_tokens as f64 * self.input_per_million
            + output_tokens as f64 * self.output_per_million)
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
                .map(|(m, i, o)| {
                    (
                        m.to_string(),
                        ModelPrice {
                            input_per_million: *i,
                            output_per_million: *o,
                        },
                    )
                })
                .collect(),
        )
    }
}

impl PricingProvider for StaticPricing {
    fn price(&self, model: &str) -> Option<ModelPrice> {
        self.0.get(model).copied()
    }
}
