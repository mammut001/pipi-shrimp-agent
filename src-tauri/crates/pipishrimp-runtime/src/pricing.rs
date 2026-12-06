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

/// Cache writes with the one-hour lifetime are billed at twice the input price (the table only
/// lists the five-minute write price).
fn for_cache_lifetime(mut price: ModelPrice, one_hour: bool) -> ModelPrice {
    if one_hour && price.cache_write_per_million.is_some() {
        price.cache_write_per_million = Some(price.input_per_million * 2.0);
    }
    price
}

impl PricingProvider for EnginePricing {
    fn price(&self, model: &str) -> Option<ModelPrice> {
        self.exact
            .get(&model.trim().to_ascii_lowercase())
            .or_else(|| self.normalized.get(&normalize(model)))
            .copied()
            .map(|p| for_cache_lifetime(p, pipishrimp_engine::pricing::one_hour_cache()))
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
    fn a_one_hour_cache_write_is_priced_at_twice_the_input_price() {
        let five = ModelPrice::new(2.0, 10.0).with_cache(0.1, 2.5);
        assert_eq!(for_cache_lifetime(five, false), five);
        assert_eq!(
            for_cache_lifetime(five, true).cache_write_per_million,
            Some(4.0)
        );
        // no published cache price: nothing to adjust
        let none = ModelPrice::new(2.0, 10.0);
        assert_eq!(for_cache_lifetime(none, true), none);
    }
}
