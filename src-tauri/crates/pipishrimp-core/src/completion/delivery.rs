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

const OPEN: &str = "[[DELIVERY]]";
const CLOSE: &str = "[[/DELIVERY]]";

/// Keeps delivery reports out of text shown to a person, whole or as it streams.
///
/// Only an unmistakable report is hidden: the opening tag starts a line, outside fenced code,
/// and what is between the tags is a JSON object with a summary. Everything else, including a
/// mention of the tag in prose, is shown.
#[derive(Default)]
pub struct DeliveryFilter {
    buf: String,
    /// `buf` continues a line whose start was already decided.
    mid_line: bool,
    fenced: bool,
    /// Summary of the first report hidden since the last `finish`.
    summary: Option<String>,
    shown: bool,
}

enum AtLineStart {
    Wait,
    Plain,
    Fence,
    Block { len: usize, summary: String },
}

fn summary_of(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body.trim()).ok()?;
    let s = v.as_object()?.get("summary")?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl DeliveryFilter {
    fn line_start(&self, end: bool) -> AtLineStart {
        use AtLineStart as L;
        let undecided = if end { L::Plain } else { L::Wait };
        let rest = self.buf.trim_start_matches([' ', '\t']);
        let indent = self.buf.len() - rest.len();
        if rest.is_empty() {
            return undecided;
        }
        for f in ["```", "~~~"] {
            if rest.starts_with(f) {
                return L::Fence;
            }
            if f.starts_with(rest) {
                return undecided;
            }
        }
        if self.fenced || indent > 3 {
            return L::Plain;
        }
        let head = &rest.as_bytes()[..rest.len().min(OPEN.len())];
        if !head.eq_ignore_ascii_case(&OPEN.as_bytes()[..head.len()]) {
            return L::Plain;
        }
        if head.len() < OPEN.len() {
            return undecided;
        }
        let after = &rest[OPEN.len()..];
        match after.trim_start().chars().next() {
            None => undecided,
            Some('{') => {
                let Some(j) = after.to_ascii_lowercase().find(&CLOSE.to_ascii_lowercase()) else {
                    return undecided;
                };
                match summary_of(&after[..j]) {
                    Some(summary) => L::Block {
                        len: indent + OPEN.len() + j + CLOSE.len(),
                        summary,
                    },
                    None => L::Plain,
                }
            }
            Some(_) => L::Plain,
        }
    }

    fn drain(&mut self, end: bool) -> String {
        let mut out = String::new();
        while !self.buf.is_empty() {
            if !self.mid_line {
                match self.line_start(end) {
                    AtLineStart::Wait => break,
                    AtLineStart::Block { len, summary } => {
                        self.buf.drain(..len);
                        self.summary.get_or_insert(summary);
                        self.mid_line = true;
                        continue;
                    }
                    AtLineStart::Fence => self.fenced = !self.fenced,
                    AtLineStart::Plain => {}
                }
            }
            let n = self.buf.find('\n').map_or(self.buf.len(), |i| i + 1);
            self.mid_line = !self.buf[..n].ends_with('\n');
            out.extend(self.buf.drain(..n));
        }
        self.shown |= !out.trim().is_empty();
        out
    }

    /// The next piece of a message; returns what can be printed now.
    pub fn push(&mut self, chunk: &str) -> String {
        self.buf.push_str(chunk);
        self.drain(false)
    }

    /// End of a message: whatever was held is printed (an unclosed block too). A message that
    /// was nothing but a report prints the report's summary.
    pub fn finish(&mut self) -> String {
        let mut out = self.drain(true);
        let done = std::mem::take(self);
        if let Some(s) = done.summary.filter(|_| !done.shown) {
            out.push_str(&s);
        }
        out
    }
}

/// `text` as it should be shown to a person: without its delivery reports (see
/// [`DeliveryFilter`]). A reply that is nothing but the report becomes the report's summary.
pub fn strip_delivery(text: &str) -> String {
    let mut f = DeliveryFilter {
        buf: text.to_string(),
        ..DeliveryFilter::default()
    };
    let out = f.drain(true);
    let Some(summary) = f.summary else {
        return text.to_string();
    };
    match out.trim() {
        "" => summary,
        t => t.to_string(),
    }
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
    fn a_mention_of_the_tag_hides_nothing() {
        let kept = "I fixed the parser: it now accepts a `[[DELIVERY]]` tag in lowercase.\n\nWARNING: I also deleted config/prod.yaml.\nNext step: rotate the token.";
        let reply = format!("{kept}\n\n{DELIVERY_EXAMPLE}");
        assert_eq!(strip_delivery(&reply), kept);
        let line = "[[DELIVERY]] is the tag.\nWARNING: prod.yaml is gone.";
        assert_eq!(strip_delivery(&format!("{line}\n{DELIVERY_EXAMPLE}")), line);
        for keep in [
            "[[DELIVERY]]\n{ broken\nWARNING\n[[/DELIVERY]]",
            "see [[DELIVERY]]{\"summary\":\"x\"}[[/DELIVERY]] inline",
            "a\n[[DELIVERY]]\nunclosed",
        ] {
            assert_eq!(strip_delivery(keep), keep);
        }
    }

    #[test]
    fn the_stream_shows_the_same_text_however_it_is_chunked() {
        let kept = "It accepts `[[DELIVERY]]` now.\n[[DELIVERY]] tags nest.\n```\n[[DELIVERY]]\n{\"summary\":\"example\"}\n[[/DELIVERY]]\n```\nWARNING: rotate the token.\n";
        let reply = format!("{kept}{DELIVERY_EXAMPLE}");
        for size in [1, 3, 7, reply.len()] {
            let mut f = DeliveryFilter::default();
            let mut out = String::new();
            for c in reply.as_bytes().chunks(size) {
                out.push_str(&f.push(std::str::from_utf8(c).unwrap()));
            }
            out.push_str(&f.finish());
            assert_eq!(out, kept, "chunks of {size}");
        }
    }

    #[test]
    fn a_message_that_is_only_the_report_streams_its_summary() {
        let mut f = DeliveryFilter::default();
        assert_eq!(f.push(DELIVERY_EXAMPLE), "");
        assert_eq!(f.finish(), "what this turn did");
        assert_eq!(f.finish(), "");
        assert_eq!(f.push("next\n"), "next\n");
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
