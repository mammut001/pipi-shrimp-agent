//! [`PricingProvider`] over the engine's model pricing table (OpenRouter
//! catalog snapshot, refreshed by the desktop app). Unknown model => `None`.
//!
//! Model ids from providers rarely match the catalog keys verbatim
//! (`claude-haiku-4-5-20251001` vs `anthropic/claude-haiku-4.5`), so lookups
//! try the exact key first and then a normalised form: lower-case, provider
//! prefix removed, `.` -> `-`, trailing `-YYYYMMDD` date dropped. Catalog
//! variants with a `:suffix` (`:free`, `:batch`...) are only matched exactly,
//! never by normalisation, so a batch price is not used for a normal model.

use pipishrimp_core::{ModelPrice, PricingProvider};
use pipishrimp_engine::pricing::{self, PricingTable};
use std::collections::HashMap;

pub struct EnginePricing {
    exact: HashMap<String, ModelPrice>,
    normalized: HashMap<String, ModelPrice>,
}

fn normalize(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower).replace('.', "-");
    // drop a trailing -YYYYMMDD
    if let Some((head, tail)) = base.rsplit_once('-') {
        if tail.len() == 8 && tail.chars().all(|c| c.is_ascii_digit()) {
            return head.to_string();
        }
    }
    base
}

impl EnginePricing {
    pub fn from_table(table: &PricingTable) -> Self {
        let mut exact = HashMap::new();
        let mut normalized: HashMap<String, ModelPrice> = HashMap::new();
        for (id, p) in &table.models {
            let mut price = ModelPrice::new(p.input, p.output);
            // The table stores 0 for "not published": that means unknown, not free.
            if p.cache_read > 0.0 {
                price.cache_read_per_million = Some(p.cache_read);
            }
            if p.cache_write > 0.0 {
                price.cache_write_per_million = Some(p.cache_write);
            }
            exact.insert(id.to_ascii_lowercase(), price);
            if !id.contains(':') {
                // BTreeMap order: first (non-retired preferred) wins on collisions.
                if p.retired && normalized.contains_key(&normalize(id)) {
                    continue;
                }
                normalized.entry(normalize(id)).or_insert(price);
            }
        }
        Self { exact, normalized }
    }

    /// The saved/bundled table (same file the desktop app maintains).
    pub fn load() -> Self {
        Self::from_table(&pricing::load_pricing_table())
    }
}

// One-hour cache writes are priced from `TokenUsage::cache_write_1h_tokens` (twice the input
// price, see `ModelPrice::usage_cost_usd`); the table's write price is the five-minute one.

impl PricingProvider for EnginePricing {
    fn price(&self, model: &str) -> Option<ModelPrice> {
        self.exact
            .get(&model.trim().to_ascii_lowercase())
            .or_else(|| self.normalized.get(&normalize(model)))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_engine::pricing::{ModelPrice as EP, PricingMeta};

    fn table() -> PricingTable {
        let mk = |i: f64, o: f64| EP {
            input: i,
            output: o,
            cache_read: 0.0,
            cache_write: 0.0,
            name: None,
            canonical_slug: None,
            context_length: None,
            retired: false,
        };
        PricingTable {
            meta: PricingMeta {
                source: "t".into(),
                updated_at: "t".into(),
                count: 3,
                active_count: 3,
                retained_count: 0,
            },
            models: [
                ("anthropic/claude-haiku-4.5".to_string(), mk(1.0, 5.0)),
                ("anthropic/claude-haiku-4.5:batch".to_string(), mk(0.5, 2.5)),
                ("openai/gpt-x".to_string(), mk(2.0, 8.0)),
            ]
            .into(),
        }
    }

    #[test]
    fn matches_exact_and_normalised_ids_and_unknown_is_none() {
        let p = EnginePricing::from_table(&table());
        let want = Some(ModelPrice::new(1.0, 5.0));
        assert_eq!(p.price("anthropic/claude-haiku-4.5"), want);
        assert_eq!(p.price("claude-haiku-4-5-20251001"), want);
        assert_eq!(p.price("Claude-Haiku-4.5"), want);
        assert_eq!(
            p.price("anthropic/claude-haiku-4.5:batch")
                .unwrap()
                .input_per_million,
            0.5
        );
        assert_eq!(p.price("gpt-x").unwrap().output_per_million, 8.0);
        assert_eq!(p.price("totally-unknown-model"), None);
    }

    #[test]
    fn bundled_snapshot_loads() {
        let p = EnginePricing::from_table(&pricing::bundled_snapshot());
        assert!(p.price("anthropic/claude-haiku-4.5").is_some());
    }

    #[test]
    fn the_bundled_snapshot_prices_the_current_claude_models() {
        // A standalone CLI never ran the desktop app, so it has no refreshed table: the snapshot that
        // ships with the build must already know the models people use today.
        let p = EnginePricing::from_table(&pipishrimp_engine::pricing::bundled_snapshot());
        for id in [
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
            "claude-opus-5-5",
            "claude-sonnet-5",
        ] {
            let price = p
                .price(id)
                .unwrap_or_else(|| panic!("no bundled price for {id}"));
            assert!(
                price.input_per_million > 0.0 && price.output_per_million > 0.0,
                "{id}"
            );
        }
    }

    #[test]
    fn one_hour_cache_writes_are_priced_at_twice_the_input_price_the_rest_at_the_table_price() {
        let p = ModelPrice::new(2.0, 10.0).with_cache(0.1, 2.5);
        let u = |w: u64, w1h: u64| pipishrimp_protocol::TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            model: None,
            cache_read_tokens: 0,
            cache_write_tokens: w,
            cache_write_1h_tokens: w1h,
            context_tokens: 0,
            context_window: 0,
        };
        // all plain input
        assert!((p.usage_cost_usd(&u(0, 0)) - 2.0).abs() < 1e-9);
        // all five-minute writes: 2.5 / M
        assert!((p.usage_cost_usd(&u(1_000_000, 0)) - 2.5).abs() < 1e-9);
        // all one-hour writes: 2 x 2.0 / M
        assert!((p.usage_cost_usd(&u(1_000_000, 1_000_000)) - 4.0).abs() < 1e-9);
        // half and half
        assert!((p.usage_cost_usd(&u(1_000_000, 500_000)) - 3.25).abs() < 1e-9);
    }
}
