//! Display width as ratatui draws it: per grapheme cluster, so `⚠️` (a narrow sign followed by
//! an emoji selector) takes two columns, not the one its characters add up to.

use ratatui::style::Style;
use ratatui::text::Span;
use std::ops::Range;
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

/// Word wrap of one source line, given as its [`clusters`]: the clusters of each screen row.
///
/// A row breaks at a space, or next to a wide cluster (CJK needs no spaces); a word longer than
/// the row is cut. A break leaves no space at the end of a row or the start of the next, while
/// the indentation of the source line stays. Always returns at least one row.
pub fn wrap_ranges(parts: &[(&str, usize)], max: usize) -> Vec<Range<usize>> {
    let max = max.max(1);
    let space = |i: usize| parts[i].0 == " ";
    let mut rows = Vec::new();
    let (mut start, mut i, mut used) = (0, 0, 0);
    // Where the current row may end, and whether it holds more than spaces yet.
    let (mut brk, mut text) = (None, false);
    while i < parts.len() {
        let w = parts[i].1;
        if text && (space(i) || space(i - 1) || w >= 2 || parts[i - 1].1 >= 2) {
            brk = Some(i);
        }
        if used + w > max && i > start {
            let cut = brk.unwrap_or(i);
            let mut end = cut;
            while end > start && space(end - 1) {
                end -= 1;
            }
            if end > start {
                rows.push(start..end);
            }
            start = cut;
            while start < parts.len() && space(start) {
                start += 1;
            }
            // At most one row is read again, so the whole stays linear in the text.
            (i, used, brk, text) = (start, 0, None, false);
            continue;
        }
        used += w;
        text |= !space(i);
        i += 1;
    }
    if start < parts.len() || rows.is_empty() {
        rows.push(start..parts.len());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapped(s: &str, max: usize) -> Vec<String> {
        let parts = clusters(s);
        wrap_ranges(&parts, max)
            .into_iter()
            .map(|r| parts[r].iter().map(|p| p.0).collect())
            .collect()
    }

    #[test]
    fn rows_break_between_words() {
        assert_eq!(
            wrapped("inside a tool result before acting", 22),
            ["inside a tool result", "before acting"]
        );
        assert_eq!(wrapped("hello     world", 7), ["hello", "world"]);
        assert_eq!(wrapped("hello     ", 5), ["hello"]);
        assert_eq!(wrapped("a abcdefghij b", 4), ["a", "abcd", "efgh", "ij b"]);
        assert_eq!(wrapped("    one two", 8), ["    one", "two"]);
        assert_eq!(wrapped("    abcdefgh", 8), ["    abcd", "efgh"]);
        assert_eq!(wrapped("      x", 4), ["x"]);
        assert_eq!(wrapped("", 4), [""]);
        assert_eq!(wrapped("        ", 4), [""]);
    }

    #[test]
    fn cjk_breaks_anywhere_even_after_a_space() {
        assert_eq!(wrapped("你好世界你好", 8), ["你好世界", "你好"]);
        assert_eq!(wrapped("见 你好世界你好", 9), ["见 你好世", "界你好"]);
        assert_eq!(wrapped("abc你好", 5), ["abc你", "好"]);
    }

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
