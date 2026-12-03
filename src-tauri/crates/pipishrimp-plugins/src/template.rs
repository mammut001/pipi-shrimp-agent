//! Command templates. Pure text substitution, nothing is executed.
//!
//! `{{args}}` and `{{workdir}}` are replaced in a single pass over the
//! template, so substituted text is never scanned again (user arguments
//! containing `{{workdir}}` stay literal). If the template has no `{{args}}`
//! and arguments were given, they are appended after a blank line.

pub fn expand_template(template: &str, args: &str, workdir: &str) -> String {
    let args = args.trim();
    let mut out = String::with_capacity(template.len() + args.len());
    let mut rest = template;
    let mut used_args = false;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(r) = tail.strip_prefix("{{args}}") {
            out.push_str(args);
            used_args = true;
            rest = r;
        } else if let Some(r) = tail.strip_prefix("{{workdir}}") {
            out.push_str(workdir);
            rest = r;
        } else {
            out.push_str("{{");
            rest = &tail[2..];
        }
    }
    out.push_str(rest);
    if !used_args && !args.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("\nArguments: ");
        out.push_str(args);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes() {
        assert_eq!(
            expand_template("Review {{args}} in {{workdir}}.", " auth ", "/w"),
            "Review auth in /w."
        );
        assert_eq!(
            expand_template("a {{args}} b {{args}}", "x", "/w"),
            "a x b x"
        );
        assert_eq!(
            expand_template("{{other}} {{", "x", "/w"),
            "{{other}} {{\n\nArguments: x"
        );
    }

    #[test]
    fn no_args_placeholder_appends() {
        assert_eq!(
            expand_template("Do it.\n", "now", "/w"),
            "Do it.\n\nArguments: now"
        );
        assert_eq!(expand_template("Do it.", "", "/w"), "Do it.");
    }

    #[test]
    fn args_are_text_only() {
        // args containing placeholders or template syntax are not re-expanded
        let out = expand_template(
            "Q: {{args}} @ {{workdir}}",
            "{{workdir}} {{args}} $(rm -rf /)",
            "/real",
        );
        assert_eq!(out, "Q: {{workdir}} {{args}} $(rm -rf /) @ /real");
    }
}
