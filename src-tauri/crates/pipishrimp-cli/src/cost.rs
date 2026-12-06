//! List prices for cost estimates (the bundled or saved price table, the same one the desktop uses).

use pipishrimp_core::{ModelPrice, PricingProvider};

/// Prices of a model id for each class of token, when the table has the model.
pub fn list_price(model: &str) -> Option<ModelPrice> {
    pipishrimp_runtime::pricing::EnginePricing::load().price(model)
}

/// "≈$0.0123": four decimals under ten cents, two above.
pub fn money(usd: f64) -> String {
    if usd < 0.1 {
        format!("\u{2248}${usd:.4}")
    } else {
        format!("\u{2248}${usd:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_uses_four_decimals_for_small_amounts() {
        assert_eq!(money(0.0123456), "\u{2248}$0.0123");
        assert_eq!(money(1.2345), "\u{2248}$1.23");
    }
}
