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
    loop {
        if after.is_empty() {
            // Unterminated frontmatter: treat the whole text as body.
            return (BTreeMap::new(), text);
        }
        let end = after.find('\n').unwrap_or(after.len());
        let line = &after[..end];
        after = &after[(end + 1).min(after.len())..];
        if line.trim() == "---" {
            return (keys, after);
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if !k.is_empty() && !k.contains(char::is_whitespace) {
                keys.insert(k.to_string(), trim_value(v));
            }
        }
    }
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
    fn no_or_unterminated_frontmatter() {
        assert!(parse("# just text").0.is_empty());
        let (k, b) = parse("---\nname: x\nno end");
        assert!(k.is_empty());
        assert!(b.starts_with("---"));
    }
}
