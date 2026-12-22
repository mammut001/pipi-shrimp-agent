//! Light markdown subset -> styled, width-wrapped ratatui lines.
//!
//! Streaming-safe: every function is total over arbitrary (possibly cut-off)
//! input. An unterminated fence renders as an open code block, an unterminated
//! `**` styles to the end of its line, other unterminated markers stay literal.

use super::width::{clusters, prefix, width as columns};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

type Cell = (char, Style);
/// One grapheme cluster, in the style of its first character.
type Cluster = (String, Style);

const CODE_BG: Color = Color::Indexed(236);

fn inline_code_style() -> Style {
    Style::default().fg(Color::Yellow)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric()
}

/// Parse inline emphasis/code into styled chars.
fn inline(text: &str, base: Style) -> Vec<Cell> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    inline_chars(&chars, base, &mut out);
    out
}

fn find_seq(chars: &[char], from: usize, pat: &[char]) -> Option<usize> {
    if chars.len() < pat.len() {
        return None;
    }
    (from..=chars.len() - pat.len()).find(|&i| chars[i..i + pat.len()] == *pat)
}

fn inline_chars(chars: &[char], base: Style, out: &mut Vec<Cell>) {
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            '\\' if next.is_some_and(|n| "*_`\\#".contains(n)) => {
                out.push((chars[i + 1], base));
                i += 2;
            }
            '`' => {
                if let Some(j) = chars[i + 1..]
                    .iter()
                    .position(|&x| x == '`')
                    .map(|p| p + i + 1)
                {
                    let st = base.patch(inline_code_style());
                    out.extend(chars[i + 1..j].iter().map(|&x| (x, st)));
                    i = j + 1;
                } else {
                    out.push((c, base));
                    i += 1;
                }
            }
            '*' if next == Some('*') && chars.get(i + 2).is_some_and(|n| !n.is_whitespace()) => {
                let st = base.add_modifier(Modifier::BOLD);
                match find_seq(chars, i + 2, &['*', '*']) {
                    Some(j) if j > i + 2 => {
                        inline_chars(&chars[i + 2..j], st, out);
                        i = j + 2;
                    }
                    Some(_) => {
                        out.extend(['*', '*'].map(|x| (x, base)));
                        i += 2;
                    }
                    None => {
                        // Streaming: bold until the closer arrives.
                        inline_chars(&chars[i + 2..], st, out);
                        i = chars.len();
                    }
                }
            }
            '*' | '_' => {
                let prev_ok = c == '*' || i == 0 || !is_word(chars[i - 1]);
                let open_ok = next.is_some_and(|n| !n.is_whitespace() && n != c);
                let close = if prev_ok && open_ok {
                    (i + 2..chars.len()).find(|&j| {
                        chars[j] == c
                            && !chars[j - 1].is_whitespace()
                            && (c == '*' || chars.get(j + 1).is_none_or(|&n| !is_word(n)))
                    })
                } else {
                    None
                };
                match close {
                    Some(j) => {
                        inline_chars(&chars[i + 1..j], base.add_modifier(Modifier::ITALIC), out);
                        i = j + 1;
                    }
                    None => {
                        out.push((c, base));
                        i += 1;
                    }
                }
            }
            _ => {
                out.push((c, base));
                i += 1;
            }
        }
    }
}

/// Group styled chars into the clusters the screen draws.
fn group(cells: Vec<Cell>) -> Vec<Cluster> {
    let text: String = cells.iter().map(|(c, _)| *c).collect();
    let mut styles = cells.iter().map(|(_, s)| *s);
    clusters(&text)
        .into_iter()
        .map(|(g, _)| {
            let style = styles.next().unwrap_or_default();
            for _ in g.chars().skip(1) {
                styles.next();
            }
            (g.to_string(), style)
        })
        .collect()
}

fn cells_width(cells: &[Cluster]) -> usize {
    cells.iter().map(|(g, _)| columns(g)).sum()
}

/// Greedy wrap preferring spaces; falls back to a hard break (CJK, long words).
fn wrap_cells(cells: Vec<Cell>, width: usize) -> Vec<Vec<Cluster>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<Cluster>> = Vec::new();
    let mut cur: Vec<Cluster> = Vec::new();
    let mut w = 0;
    for cell in group(cells) {
        let cw = columns(&cell.0);
        if w + cw > width && !cur.is_empty() {
            let brk = if cell.0 == " " {
                None
            } else {
                cur.iter().rposition(|(c, _)| c == " ").filter(|&p| p > 0)
            };
            match brk {
                Some(p) => {
                    let rest = cur.split_off(p + 1);
                    while cur.last().is_some_and(|(c, _)| c == " ") {
                        cur.pop();
                    }
                    lines.push(std::mem::replace(&mut cur, rest));
                }
                None => lines.push(std::mem::take(&mut cur)),
            }
            w = cells_width(&cur);
            if cell.0 == " " && cur.is_empty() {
                continue;
            }
        }
        cur.push(cell);
        w += cw;
    }
    lines.push(cur);
    lines
}

fn to_line(prefix: &str, prefix_style: Style, cells: &[Cluster]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_string(), prefix_style));
    }
    let mut buf = String::new();
    let mut cur: Option<Style> = None;
    for (c, st) in cells {
        if cur != Some(*st) {
            if let Some(s) = cur {
                spans.push(Span::styled(std::mem::take(&mut buf), s));
            }
            cur = Some(*st);
        }
        buf.push_str(c);
    }
    if let Some(s) = cur {
        spans.push(Span::styled(buf, s));
    }
    Line::from(spans)
}

fn push_block(
    lines: &mut Vec<Line<'static>>,
    first: &str,
    cont: &str,
    prefix_style: Style,
    cells: Vec<Cell>,
    width: usize,
) {
    let pw = columns(first);
    for (i, l) in wrap_cells(cells, width.saturating_sub(pw).max(1))
        .iter()
        .enumerate()
    {
        lines.push(to_line(if i == 0 { first } else { cont }, prefix_style, l));
    }
}

fn fence_marker(line: &str) -> Option<&str> {
    let t = line.trim_start();
    (t.starts_with("```") || t.starts_with("~~~")).then_some(t)
}

fn list_item(line: &str) -> Option<(String, &str)> {
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    let pad = " ".repeat(indent.min(8));
    for m in ["- ", "* ", "+ "] {
        if let Some(r) = rest.strip_prefix(m) {
            return Some((format!("{pad}• "), r));
        }
    }
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let after = &rest[digits..];
        if let Some(r) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return Some((format!("{pad}{}. ", &rest[..digits]), r));
        }
    }
    None
}

fn is_rule(t: &str) -> bool {
    let t = t.trim();
    t.len() >= 3
        && ["-", "*", "_"]
            .iter()
            .any(|m| t.chars().all(|c| m.starts_with(c)))
}

/// `s` cut to at most `max` display columns, ending in `…` when something was dropped.
fn fit_columns(s: &str, max: usize) -> String {
    if columns(s) <= max {
        return s.to_string();
    }
    format!("{}…", prefix(s, max.saturating_sub(1)).0)
}

/// Render `text` as styled lines no wider than `width` columns.
pub fn render(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(4);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut lines: Vec<Line<'static>> = Vec::new();
    // The open fence's character and length: only a fence of the same character, at least as long,
    // closes it (a ``` inside a ````md block is content).
    let mut fence: Option<(char, usize)> = None;
    for raw in text.split('\n') {
        // A tab has no width here but takes a cell on screen, where it is drawn as U+FFFD.
        let raw = raw.replace('\t', "    ");
        let raw = raw.as_str();
        if let Some((fc, flen)) = fence {
            if fence_marker(raw).is_some_and(|m| {
                let m = m.trim_end();
                m.chars().all(|c| c == fc) && m.chars().count() >= flen
            }) {
                fence = None;
                continue;
            }
            let code = Style::default().bg(CODE_BG);
            for part in wrap_cells(raw.chars().map(|c| (c, code)).collect(), width - 2) {
                let pad = (width - 2).saturating_sub(cells_width(&part));
                let mut l = to_line("  ", code, &part);
                l.spans.push(Span::styled(" ".repeat(pad), code));
                lines.push(l);
            }
            continue;
        }
        if let Some(m) = fence_marker(raw) {
            let fc = m.chars().next().unwrap_or('`');
            fence = Some((fc, m.chars().take_while(|&c| c == fc).count()));
            let lang = m.trim_start_matches(['`', '~']).trim();
            let label = if lang.is_empty() { "code" } else { lang };
            // A long info string (`python title="a long file name.py"`) must not push the header
            // past the pane: cut it to fit.
            let label = fit_columns(label, width.saturating_sub(3).max(1));
            lines.push(Line::from(Span::styled(format!("╭─ {label}"), dim)));
            continue;
        }
        let t = raw.trim_start();
        if t.is_empty() {
            if !lines.last().is_some_and(|l| l.spans.is_empty()) {
                lines.push(Line::default());
            }
        } else if let Some(h) = t.strip_prefix('#').filter(|_| t.starts_with('#')) {
            let level = 1 + h.chars().take_while(|&c| c == '#').count();
            let body = h.trim_start_matches('#');
            if level <= 6 && (body.is_empty() || body.starts_with(' ')) {
                let mut st = Style::default()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::Cyan);
                if level == 1 {
                    st = st.add_modifier(Modifier::UNDERLINED);
                }
                push_block(&mut lines, "", "", st, inline(body.trim(), st), width);
            } else {
                push_block(
                    &mut lines,
                    "",
                    "",
                    dim,
                    inline(raw, Style::default()),
                    width,
                );
            }
        } else if is_rule(t) {
            lines.push(Line::from(Span::styled("─".repeat(width.min(60)), dim)));
        } else if let Some(q) = t.strip_prefix('>') {
            let st = Style::default().fg(Color::Gray);
            let q = q.strip_prefix(' ').unwrap_or(q);
            push_block(&mut lines, "▎ ", "▎ ", dim, inline(q, st), width);
        } else if let Some((marker, body)) = list_item(raw) {
            let cont = " ".repeat(marker.chars().count());
            push_block(
                &mut lines,
                &marker,
                &cont,
                dim,
                inline(body, Style::default()),
                width,
            );
        } else {
            push_block(
                &mut lines,
                "",
                "",
                dim,
                inline(raw, Style::default()),
                width,
            );
        }
    }
    while lines.last().is_some_and(|l| l.spans.is_empty()) {
        lines.pop();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }
    fn has_mod(lines: &[Line], text: &str, m: Modifier) -> bool {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .any(|s| s.content.contains(text) && s.style.add_modifier.contains(m))
    }

    #[test]
    fn emphasis_and_code() {
        let l = render("a **bold** and *it* and `x*y`", 80);
        assert_eq!(plain(&l), vec!["a bold and it and x*y"]);
        assert!(has_mod(&l, "bold", Modifier::BOLD));
        assert!(has_mod(&l, "it", Modifier::ITALIC));
        assert!(!has_mod(&l, "x*y", Modifier::ITALIC));
    }

    #[test]
    fn literals_are_kept() {
        assert_eq!(
            plain(&render("2 * 3 * 4 and snake_case_name", 80)),
            vec!["2 * 3 * 4 and snake_case_name"]
        );
        assert_eq!(plain(&render("a ** b", 80)), vec!["a ** b"]);
    }

    #[test]
    fn headings_lists_quotes_rules() {
        let src = "# Title\n\n- one\n  - two\n1. first\n> quoted\n---";
        let p = plain(&render(src, 40));
        assert_eq!(p[0], "Title");
        assert!(p.contains(&"• one".to_string()));
        assert!(p.contains(&"  • two".to_string()));
        assert!(p.contains(&"1. first".to_string()));
        assert!(p.contains(&"▎ quoted".to_string()));
        assert!(p.last().unwrap().starts_with("───"));
    }

    #[test]
    fn fenced_code_with_label_and_unterminated() {
        let done = plain(&render("x\n```rust\nlet a = 1;\n```\ny", 30));
        assert_eq!(done[1], "╭─ rust");
        assert!(done[2].starts_with("  let a = 1;"));
        assert_eq!(done[3], "y");
        // streaming: no closing fence yet
        let open = render("x\n```py\nprint(1)", 30);
        assert_eq!(plain(&open)[1], "╭─ py");
        assert!(plain(&open)[2].starts_with("  print(1)"));
        // code lines get a background
        assert!(open[2].spans.iter().any(|s| s.style.bg == Some(CODE_BG)));
    }

    #[test]
    fn a_shorter_or_different_fence_inside_a_block_does_not_close_it() {
        let p = plain(&render("````md\n```\ninner\n```\n~~~\n````\nafter", 30));
        let joined = p.join("|");
        assert!(joined.contains("inner"), "{joined}");
        // everything up to the 4-backtick close is code; `after` is outside it
        assert_eq!(p.last().unwrap(), "after");
        assert!(
            p.iter().filter(|l| l.starts_with("╭─")).count() == 1,
            "{p:?}"
        );
    }

    #[test]
    fn a_long_code_fence_label_is_cut_to_the_width() {
        let l = plain(&render(
            "```python title=\"a very long file name.py\"\nx\n```",
            16,
        ));
        assert_eq!(l[0], "╭─ python title…");
        assert!(l[0].chars().count() <= 16);
        // short labels are untouched
        assert_eq!(plain(&render("```rust\nx\n```", 16))[0], "╭─ rust");
    }

    #[test]
    fn streaming_prefixes_never_panic() {
        let src = "# H\n**bold *it* `c` _x_\n```rs\nfn 你好() {}\n```\n> q\n1. a\n- b 你好吗\\";
        let mut acc = String::new();
        for ch in src.chars() {
            acc.push(ch);
            for w in [8usize, 9, 13, 40] {
                for l in render(&acc, w) {
                    let n: usize = l.spans.iter().map(|s| columns(&s.content)).sum();
                    assert!(n <= w.max(4), "line too wide ({n} > {w}) for {acc:?}");
                }
            }
        }
    }

    /// Random markdown-ish soup (unbalanced emphasis, fences, wide and zero-width characters, lone
    /// backslashes): rendering never panics and, at realistic widths, never exceeds the width.
    #[test]
    fn random_markdown_soup_never_panics_or_overflows() {
        const TOKENS: &[&str] = &[
            "*", "**", "_", "__", "`", "```", "```rs\n", "\n", "\n\n", "# ", "## ", "> ", "- ",
            "1. ", "10. ", "\\", "[", "](", ")", "|", " ", "  ", "\t", "word", "你好", "😀", "é",
            "\u{200d}", "\u{0301}", "~~", "---", "***", "<", ">", "&", "\0",
        ];
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..400 {
            let n = 1 + (next() % 40) as usize;
            let mut src = String::new();
            for _ in 0..n {
                src.push_str(TOKENS[(next() % TOKENS.len() as u64) as usize]);
            }
            // tiny widths (below any real terminal) must only not panic
            for w in [1usize, 2, 4] {
                let _ = render(&src, w);
            }
            for w in [8usize, 9, 20, 80] {
                for l in render(&src, w) {
                    let cols: usize = l.spans.iter().map(|s| columns(&s.content)).sum();
                    assert!(cols <= w, "line too wide ({cols} > {w}) for {src:?}");
                }
            }
        }
    }

    #[test]
    fn unterminated_bold_styles_rest_of_line() {
        let l = render("so **very imp", 80);
        assert_eq!(plain(&l), vec!["so very imp"]);
        assert!(has_mod(&l, "very imp", Modifier::BOLD));
    }

    #[test]
    fn wraps_words_and_cjk() {
        assert_eq!(
            plain(&render("hello world foo", 11)),
            vec!["hello world", "foo"]
        );
        let p = plain(&render("你好世界你好", 8));
        assert_eq!(p, vec!["你好世界", "你好"]);
        let p = plain(&render("- 你好世界你好", 8));
        assert_eq!(p, vec!["• 你好世", "  界你好"]);
    }

    #[test]
    fn emoji_with_a_variation_selector_takes_two_columns() {
        // One column short of the old count, which kept 世 on the first row.
        let p = plain(&render("⚠️你好世界", 7));
        assert_eq!(p, vec!["⚠️你好", "世界"]);
        for l in render("⚠️ ℹ️ ✔️ ❤️ 1️⃣ abcdefgh", 9) {
            let cols: usize = l.spans.iter().map(|s| columns(&s.content)).sum();
            assert!(cols <= 9, "{cols}");
        }
    }

    #[test]
    fn tabs_outside_fences_become_spaces() {
        let p = plain(&render("name\tsize\n`a\tb`\n\t- nested", 40));
        assert_eq!(p, vec!["name    size", "a    b", "    • nested"]);
    }
}
