use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryCommandRun {
    pub command: String,
    pub exit_code: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryReport {
    pub summary: String,
    pub files_changed: Vec<String>,
    pub commands_run: Vec<DeliveryCommandRun>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryParseFailureKind {
    Missing,
    InvalidJson,
    NotObject,
    MissingSummary,
    InvalidFilesChanged,
    InvalidCommandsRun,
}

pub const DELIVERY_EXAMPLE: &str = "[[DELIVERY]]\n{\"summary\":\"what this turn did\",\"files_changed\":[\"src/foo.ts\"],\"commands_run\":[{\"command\":\"pnpm test path\",\"exit_code\":0}]}\n[[/DELIVERY]]";

fn block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)\[\[DELIVERY\]\](.*?)\[\[/DELIVERY\]\]").unwrap())
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```.*?```").unwrap())
}

type ParseError = (DeliveryParseFailureKind, String);

/// `text` as it should be shown to a person: without its `[[DELIVERY]]` blocks (those inside
/// fenced code stay). A reply that is nothing but the block becomes the block's summary.
pub fn strip_delivery(text: &str) -> String {
    let fences: Vec<_> = fence_re().find_iter(text).map(|m| m.range()).collect();
    let mut out = String::new();
    let mut last = 0;
    for m in block_re().find_iter(text) {
        if fences.iter().any(|f| f.contains(&m.start())) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        last = m.end();
    }
    if last == 0 {
        return text.to_string();
    }
    out.push_str(&text[last..]);
    let out = out.trim();
    if out.is_empty() {
        return parse_delivery_report(text)
            .map(|r| r.summary)
            .unwrap_or_default();
    }
    out.to_string()
}

/// Fenced code blocks are ignored, so an example delivery block inside ```
/// does not count.
pub fn parse_delivery_report(text: &str) -> Result<DeliveryReport, ParseError> {
    use DeliveryParseFailureKind as K;
    let clean = fence_re().replace_all(text, "");
    let payload = block_re()
        .captures(&clean)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|p| !p.is_empty());
    let Some(payload) = payload else {
        return Err((K::Missing, "the [[DELIVERY]] block is missing.".into()));
    };
    let parsed: Value = serde_json::from_str(&payload).map_err(|_| {
        (
            K::InvalidJson,
            "the [[DELIVERY]] block is not valid JSON.".to_string(),
        )
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err((
            K::NotObject,
            "the [[DELIVERY]] block must be a JSON object.".into(),
        ));
    };
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(summary) = summary else {
        return Err((
            K::MissingSummary,
            "the [[DELIVERY]] block needs a non-empty summary.".into(),
        ));
    };
    let bad_files: ParseError = (
        K::InvalidFilesChanged,
        "files_changed in [[DELIVERY]] must be an array of strings.".to_string(),
    );
    let files: Vec<String> = obj
        .get("files_changed")
        .and_then(Value::as_array)
        .ok_or_else(|| bad_files.clone())?
        .iter()
        .map(|v| {
            v.as_str()
                .map(String::from)
                .ok_or_else(|| bad_files.clone())
        })
        .collect::<Result<_, _>>()?;
    let Some(cmds) = obj.get("commands_run").and_then(Value::as_array) else {
        return Err((
            K::InvalidCommandsRun,
            "commands_run in [[DELIVERY]] must be an array.".into(),
        ));
    };
    let mut commands_run = Vec::new();
    for e in cmds {
        let command = e
            .get("command")
            .and_then(Value::as_str)
            .filter(|c| !c.trim().is_empty());
        let exit = e
            .get("exit_code")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite());
        match (command, exit) {
            (Some(c), Some(x)) => commands_run.push(DeliveryCommandRun {
                command: c.into(),
                exit_code: x as i64,
            }),
            _ => {
                return Err((
                    K::InvalidCommandsRun,
                    "each commands_run entry in [[DELIVERY]] needs a command string and a numeric exit_code."
                        .into(),
                ))
            }
        }
    }
    Ok(DeliveryReport {
        summary: summary.to_string(),
        files_changed: files,
        commands_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_block_but_not_a_fenced_example() {
        let reply = format!("I fixed add().\n\n{DELIVERY_EXAMPLE}");
        assert_eq!(strip_delivery(&reply), "I fixed add().");
        assert_eq!(strip_delivery(DELIVERY_EXAMPLE), "what this turn did");
        let fenced = format!("the format is\n```\n{DELIVERY_EXAMPLE}\n```");
        assert_eq!(strip_delivery(&fenced), fenced);
        assert_eq!(strip_delivery("plain\n"), "plain\n");
    }

    #[test]
    fn parses_valid_block() {
        let r = parse_delivery_report(&format!("done\n{DELIVERY_EXAMPLE}")).unwrap();
        assert_eq!(r.files_changed, vec!["src/foo.ts"]);
        assert_eq!(r.commands_run[0].exit_code, 0);
    }

    #[test]
    fn ignores_fenced_blocks_and_reports_kinds() {
        let fenced = format!("```\n{DELIVERY_EXAMPLE}\n```");
        assert_eq!(
            parse_delivery_report(&fenced).unwrap_err().0,
            DeliveryParseFailureKind::Missing
        );
        let bad = |s: &str| {
            parse_delivery_report(&format!("[[DELIVERY]]{s}[[/DELIVERY]]"))
                .unwrap_err()
                .0
        };
        assert_eq!(bad("nope"), DeliveryParseFailureKind::InvalidJson);
        assert_eq!(bad("[1]"), DeliveryParseFailureKind::NotObject);
        assert_eq!(bad("{}"), DeliveryParseFailureKind::MissingSummary);
        assert_eq!(
            bad(r#"{"summary":"x","files_changed":[1]}"#),
            DeliveryParseFailureKind::InvalidFilesChanged
        );
        assert_eq!(
            bad(r#"{"summary":"x","files_changed":[]}"#),
            DeliveryParseFailureKind::InvalidCommandsRun
        );
        assert_eq!(
            bad(r#"{"summary":"x","files_changed":[],"commands_run":[{"command":"a"}]}"#),
            DeliveryParseFailureKind::InvalidCommandsRun
        );
    }
}
