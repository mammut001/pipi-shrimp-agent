//! Minimal `---` frontmatter reader shared by SKILL.md and command files
//! (same flat `key: value` subset the desktop app understands).

use std::collections::BTreeMap;

pub fn trim_value(v: &str) -> String {
    v.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

/// Returns (keys, body). Text without a leading `---` line has no keys.
pub fn parse(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut keys = BTreeMap::new();
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first_end = text.find('\n').unwrap_or(text.len());
    if text[..first_end].trim() != "---" {
        return (keys, text);
    }
    let mut after = &text[(first_end + 1).min(text.len())..];
    // The key whose value the following indented lines may still belong to.
    let mut open: Option<Open> = None;
    loop {
        if after.is_empty() {
            // Unterminated frontmatter: treat the whole text as body.
            return (BTreeMap::new(), text);
        }
        let end = after.find('\n').unwrap_or(after.len());
        let line = &after[..end];
        after = &after[(end + 1).min(after.len())..];
        // An indented line is never a top-level key, nor the closing marker.
        if line.trim().is_empty() || line.starts_with([' ', '\t']) {
            if let Some(o) = &mut open {
                o.lines.push(line.trim_end());
            }
            continue;
        }
        if let Some(o) = open.take() {
            o.store(&mut keys);
        }
        if line.trim() == "---" {
            return (keys, after);
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if !k.is_empty() && !k.contains(char::is_whitespace) {
                keys.insert(k.to_string(), trim_value(v));
                open = Some(Open {
                    key: k.to_string(),
                    first: v.trim(),
                    lines: Vec::new(),
                });
            }
        }
    }
}

struct Open<'a> {
    key: String,
    first: &'a str,
    lines: Vec<&'a str>,
}

impl Open<'_> {
    /// Replace the one-line value when it is a block scalar or continues on indented lines.
    fn store(self, keys: &mut BTreeMap<String, String>) {
        let value = if let Some(newlines) = block_style(self.first) {
            let indent = self
                .lines
                .iter()
                .find(|l| !l.is_empty())
                .map_or(0, |l| l.len() - l.trim_start().len());
            let value = if newlines {
                let lines: Vec<&str> = self
                    .lines
                    .iter()
                    .map(|l| l.get(indent..).unwrap_or_else(|| l.trim_start()))
                    .collect();
                lines.join("\n")
            } else {
                let lines: Vec<&str> = self
                    .lines
                    .iter()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect();
                lines.join(" ")
            };
            value.trim_end().to_string()
        } else {
            let more: Vec<&str> = self
                .lines
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();
            // Under an empty value a list or a mapping is structure, not text.
            let nested = self.first.is_empty()
                && more
                    .first()
                    .is_some_and(|l| l.starts_with("- ") || l.ends_with(':') || l.contains(": "));
            if more.is_empty() || nested {
                return;
            }
            trim_value(&format!("{} {}", self.first, more.join(" ")))
        };
        keys.insert(self.key, value);
    }
}

/// `>` or `|`, with optional indicators and comment: `Some(true)` keeps the line breaks.
fn block_style(value: &str) -> Option<bool> {
    let newlines = match value.chars().next()? {
        '|' => true,
        '>' => false,
        _ => return None,
    };
    let rest = value[1..].trim_start_matches(|c: char| c == '+' || c == '-' || c.is_ascii_digit());
    let comment = rest.trim_start();
    (comment.is_empty() || (comment.len() < rest.len() && comment.starts_with('#')))
        .then_some(newlines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys_and_body() {
        let (k, b) = parse("---\nname: x\ndescription: \"A thing\"\n---\n# Body\n");
        assert_eq!(k["name"], "x");
        assert_eq!(k["description"], "A thing");
        assert_eq!(b, "# Body\n");
    }

    #[test]
    fn block_scalars_and_continuation_lines() {
        let (k, b) = parse(
            "---\nname: x\ndescription: >- # folded\n  Use when: a\n  name: not-a-key\n\n  ---\n  b\nother: |\n  one\n    two\nplain: starts\n  and goes on\nmetadata:\n  type: y\n---\nbody\n",
        );
        assert_eq!(k["name"], "x");
        assert_eq!(k["description"], "Use when: a name: not-a-key --- b");
        assert_eq!(k["other"], "one\n  two");
        assert_eq!(k["plain"], "starts and goes on");
        assert_eq!(k["metadata"], "");
        assert!(!k.contains_key("type"));
        assert_eq!(b, "body\n");
    }

    #[test]
    fn no_or_unterminated_frontmatter() {
        assert!(parse("# just text").0.is_empty());
        let (k, b) = parse("---\nname: x\nno end");
        assert!(k.is_empty());
        assert!(b.starts_with("---"));
    }
}
