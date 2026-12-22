//! Display width as ratatui draws it: per grapheme cluster, so `⚠️` (a narrow sign followed by
//! an emoji selector) takes two columns, not the one its characters add up to.

use ratatui::style::Style;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

/// Calls `f` with each grapheme cluster of `s` and its columns, until it returns `false`.
/// A newline takes no column.
pub fn each_cluster<'a>(s: &'a str, mut f: impl FnMut(&'a str, usize) -> bool) {
    let mut at = 0;
    for (n, line) in s.split('\n').enumerate() {
        if n > 0 {
            at += 1;
            if !f(&s[at - 1..at], 0) {
                return;
            }
        }
        // The clusters ratatui itself draws; they are contiguous pieces of `line`.
        for g in Span::raw(line).styled_graphemes(Style::default()) {
            let from = at;
            at += g.symbol.len();
            if !f(&s[from..at], g.symbol.width()) {
                return;
            }
        }
    }
}

/// The grapheme clusters of `s` with their columns.
pub fn clusters(s: &str) -> Vec<(&str, usize)> {
    let mut out = Vec::new();
    each_cluster(s, |g, w| {
        out.push((g, w));
        true
    });
    out
}

/// Terminal columns of `s`.
pub fn width(s: &str) -> usize {
    let mut total = 0;
    each_cluster(s, |_, w| {
        total += w;
        true
    });
    total
}

/// The longest start of `s` that fits in `max` columns, and the columns it takes.
pub fn prefix(s: &str, max: usize) -> (&str, usize) {
    let (mut end, mut used) = (0, 0);
    each_cluster(s, |g, w| {
        if used + w > max {
            return false;
        }
        end += g.len();
        used += w;
        true
    });
    (&s[..end], used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_are_measured_as_ratatui_draws_them() {
        for s in ["⚠️", "ℹ️", "✔️", "❤️", "1️⃣", "你", "👨\u{200d}👩\u{200d}👧"]
        {
            assert_eq!(width(s), 2, "{s}");
        }
        assert_eq!(width("⚠"), 1);
        assert_eq!(width("e\u{301}"), 1);
        assert_eq!(width("a\u{200d}b"), 2);
        assert_eq!(width("ab\ncd"), 4);
        assert_eq!(prefix("a⚠️b", 2), ("a", 1));
        assert_eq!(prefix("a⚠️b", 3), ("a⚠️", 3));
    }
}
