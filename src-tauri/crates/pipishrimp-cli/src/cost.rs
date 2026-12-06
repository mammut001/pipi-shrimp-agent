//! List prices for cost estimates (the bundled or saved price table, the same one the desktop uses).

use pipishrimp_core::{ModelPrice, PricingProvider};

/// Prices of a model id for each class of token, when the table has the model.
pub fn list_price(model: &str) -> Option<ModelPrice> {
    pipishrimp_runtime::pricing::EnginePricing::load().price(model)
}

/// The cache lifetime to ask for in an interactive chat unless the user set one: people pause for
/// more than five minutes between messages, and every pause would otherwise rewrite the whole context.
pub fn chat_cache_ttl(current: Option<&str>) -> Option<&'static str> {
    current.is_none_or(|v| v.trim().is_empty()).then_some("1h")
}

/// Call before the core starts (an in-process or child core inherits the environment).
pub fn use_chat_cache_ttl() {
    let env = pipishrimp_engine::pricing::CACHE_TTL_ENV;
    if let Some(ttl) = chat_cache_ttl(std::env::var(env).ok().as_deref()) {
        std::env::set_var(env, ttl);
    }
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
    fn chats_default_to_the_one_hour_cache_unless_the_user_chose() {
        assert_eq!(chat_cache_ttl(None), Some("1h"));
        assert_eq!(chat_cache_ttl(Some("")), Some("1h"));
        assert_eq!(chat_cache_ttl(Some("5m")), None, "an explicit choice wins");
        assert_eq!(chat_cache_ttl(Some("1h")), None);
    }

    #[test]
    fn money_uses_four_decimals_for_small_amounts() {
        assert_eq!(money(0.0123456), "\u{2248}$0.0123");
        assert_eq!(money(1.2345), "\u{2248}$1.23");
    }
}
