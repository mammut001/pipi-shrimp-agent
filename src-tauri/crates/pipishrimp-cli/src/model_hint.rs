//! Recognise "your model is gone" provider errors and suggest the fix.

/// If `error_text` looks like a model-not-found / retired / deprecated /
/// invalid-model error, return a one-line hint for `model`.
pub fn model_error_hint(error_text: &str, model: &str) -> Option<String> {
    let t = error_text.to_lowercase();
    if !t.contains("model") {
        return None;
    }
    const PATTERNS: [&str; 5] = [
        "not found",
        "retired",
        "deprecated",
        "does not exist",
        "invalid model",
    ];
    if !PATTERNS.iter().any(|p| t.contains(p)) {
        return None;
    }
    let m = if model.trim().is_empty() {
        "(unknown)"
    } else {
        model
    };
    Some(format!(
        "hint: your configured model \"{m}\" is unavailable. Run `pipishrimp models` and `pipishrimp config set model <id>`."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_patterns() {
        for e in [
            "model: claude-sonnet-4-5 was not found. It was retired on 2026-11-30",
            "The model `gpt-3` does not exist",
            "Invalid model name",
            "This MODEL has been deprecated",
            "model_not_found: not found",
        ] {
            let h = model_error_hint(e, "claude-x").unwrap_or_else(|| panic!("{e}"));
            assert!(h.starts_with("hint: your configured model \"claude-x\" is unavailable."));
            assert!(
                h.contains("`pipishrimp models`")
                    && h.contains("`pipishrimp config set model <id>`")
            );
        }
    }

    #[test]
    fn ignores_unrelated_errors() {
        assert!(model_error_hint("rate limit exceeded", "m").is_none());
        assert!(
            model_error_hint("file not found: a.txt", "m").is_none(),
            "needs the word model"
        );
        assert!(model_error_hint("model overloaded, try later", "m").is_none());
        assert!(model_error_hint("", "m").is_none());
    }

    #[test]
    fn empty_model_name() {
        assert!(model_error_hint("model not found", "")
            .unwrap()
            .contains("(unknown)"));
    }
}
