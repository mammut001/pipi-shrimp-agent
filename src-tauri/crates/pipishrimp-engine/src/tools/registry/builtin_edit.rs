//! `edit_file`: surgical exact-match edits against the ORIGINAL file content.
//!
//! All edits are matched against the original text (never incrementally), each
//! `old_text` must match exactly once, edits must not overlap, and the whole
//! batch is applied atomically (nothing is written unless every edit is valid).

use std::fs;
use std::path::Path;
use std::sync::Arc;

use super::{ToolHandlerOutput, ToolMetadata, ToolRegistry};
use crate::file_ops::resolve_path as resolve_tool_path;

pub const MAX_EDIT_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DIFF_CONTEXT: usize = 3;
const DIFF_MAX_LINES: usize = 80;
const DIFF_MAX_CHARS: usize = 6000;
const MAX_REPORTED_MATCH_LINES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// Parse `{edits:[...]}` or the single-edit shape `{old_text, new_text}`.
pub fn parse_edits(args: &serde_json::Value) -> Result<Vec<Edit>, String> {
    fn one(v: &serde_json::Value, label: &str) -> Result<Edit, String> {
        let old_text = v
            .get("old_text")
            .and_then(|x| x.as_str())
            .ok_or_else(|| format!("{label}: missing string field old_text"))?;
        let new_text = v.get("new_text").and_then(|x| x.as_str()).ok_or_else(|| {
            format!("{label}: missing string field new_text (use \"\" to delete)")
        })?;
        Ok(Edit {
            old_text: old_text.to_string(),
            new_text: new_text.to_string(),
        })
    }
    let has_single = args.get("old_text").is_some() || args.get("new_text").is_some();
    match args.get("edits") {
        Some(serde_json::Value::Array(items)) => {
            if has_single {
                return Err(
                    "Provide either `edits` or top-level old_text/new_text, not both".into(),
                );
            }
            if items.is_empty() {
                return Err("`edits` must contain at least one edit".into());
            }
            items
                .iter()
                .enumerate()
                .map(|(i, v)| one(v, &format!("edit {}", i + 1)))
                .collect()
        }
        // Seen in practice: the list sent as a string, often cut short ("[{\"old_text\">...").
        Some(_) => Err(
            "pass old_text and new_text as top-level parameters (one edit_file call per \
             replacement; several calls can go in one reply)"
                .into(),
        ),
        None if has_single => Ok(vec![one(args, "edit 1")?]),
        None => Err("missing old_text and new_text".into()),
    }
}

fn line_of(text: &str, byte: usize) -> usize {
    text[..byte].bytes().filter(|b| *b == b'\n').count() + 1
}

/// All match offsets, including overlapping ones ("aa" in "aaa" is ambiguous).
fn match_offsets(haystack: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = haystack[from..].find(needle) {
        let at = from + i;
        out.push(at);
        from = at + haystack[at..].chars().next().map_or(1, |c| c.len_utf8());
    }
    out
}

/// Character-bigram similarity of two strings (Dice coefficient, 0.0..=1.0).
fn similarity(a: &str, b: &str) -> f64 {
    let grams = |s: &str| -> Vec<(char, char)> {
        let c: Vec<char> = s.chars().collect();
        c.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (ga, mut gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() {
        return if a == b { 1.0 } else { 0.0 };
    }
    let total = ga.len() + gb.len();
    let mut common = 0;
    for g in ga {
        if let Some(i) = gb.iter().position(|x| *x == g) {
            gb.swap_remove(i);
            common += 1;
        }
    }
    2.0 * common as f64 / total as f64
}

/// Where the file has what `old` probably meant, shown with the file's exact text so the next
/// try can copy it: lines equal to old_text's first line except for whitespace, or else the most
/// similar line. `None` when nothing is close.
fn closest_hint(text: &str, old: &str) -> Option<String> {
    let raw = old.lines().find(|l| !l.trim().is_empty())?;
    let first = raw.trim();
    // Very long lines (minified code) would make the comparison slow: no hint for them.
    if first.chars().count() < 4 || first.len() > 1000 {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let same: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim() == first)
        .map(|(i, _)| i)
        .take(3)
        .collect();
    let (at, label) = if !same.is_empty() {
        let label = if same.iter().any(|&i| lines[i] == raw) {
            let later =
                old.starts_with(raw) && !old[raw.len()..].trim_end_matches(['\r', '\n']).is_empty();
            if later {
                "matches (the difference is in a later line of old_text)"
            } else {
                "matches (check blank lines and line endings around it)"
            }
        } else {
            "differs only in whitespace or indentation from"
        };
        (same, label)
    } else {
        let flen = first.chars().count();
        let best = lines
            .iter()
            .enumerate()
            // A line can only reach 0.6 if its length is within reach of the first line's.
            .filter(|(_, l)| {
                let n = l.trim().chars().count();
                n <= 1000 && 2.0 * n.min(flen) as f64 / (n + flen).max(1) as f64 >= 0.6
            })
            .map(|(i, l)| (i, similarity(l.trim(), first)))
            .filter(|(_, s)| *s >= 0.6)
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        (vec![best.0], "is the closest to")
    };
    let span = old.lines().count().clamp(1, 8);
    let mut out = format!(
        " The file text at line {} {label} the first line of old_text; it reads (copy it exactly):",
        at.iter()
            .map(|i| (i + 1).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let i = at[0];
    for (n, l) in lines.iter().enumerate().skip(i).take(span) {
        let l: String = l.chars().take(200).collect();
        out.push_str(&format!("\n{:>5}| {l}", n + 1));
    }
    Some(out)
}

/// A validated edit located in the (LF-normalised for pure-CRLF files) text.
struct Span {
    start: usize,
    end: usize,
    idx: usize,
    new: String,
}

fn is_pure_crlf(original: &str) -> bool {
    original.contains("\r\n") && !original.replace("\r\n", "").contains('\n')
}

fn locate(original: &str, edits: &[Edit]) -> Result<(String, Vec<Span>, bool), String> {
    let crlf = original.contains("\r\n");
    let normalize = is_pure_crlf(original);
    let mixed = crlf && !normalize;
    let norm = |s: &str| {
        if normalize {
            s.replace("\r\n", "\n")
        } else {
            s.to_string()
        }
    };
    let text = norm(original);

    let mut spans: Vec<Span> = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        let n = i + 1;
        if e.old_text.is_empty() {
            return Err(format!(
                "edit {n}: old_text is empty; it must contain the exact text to replace."
            ));
        }
        let old = norm(&e.old_text);
        let new = norm(&e.new_text);
        if let Some(why) = crate::file_ops::elision_error(&new, &old) {
            return Err(format!("edit {n}: {why}"));
        }
        if old == new {
            return Err(format!(
                "edit {n}: old_text and new_text are identical (no-op)."
            ));
        }
        let hits = match_offsets(&text, &old);
        match hits.len() {
            0 => {
                let mut msg = format!(
                    "edit {n}: old_text matched 0 times in the original file; it must match exactly once. \
                     Re-read the file and copy the text exactly (whitespace and indentation included)."
                );
                if mixed {
                    msg.push_str(" Note: the file has mixed CRLF/LF line endings, so multi-line old_text must use the file's exact line endings.");
                }
                if let Some(hint) = closest_hint(&text, &old) {
                    msg.push_str(&hint);
                }
                return Err(msg);
            }
            1 => spans.push(Span {
                start: hits[0],
                end: hits[0] + old.len(),
                idx: i,
                new,
            }),
            c => {
                let shown: Vec<String> = hits
                    .iter()
                    .take(MAX_REPORTED_MATCH_LINES)
                    .map(|h| line_of(&text, *h).to_string())
                    .collect();
                let more = if c > shown.len() { ", ..." } else { "" };
                return Err(format!(
                    "edit {n}: old_text matched {c} times (at lines {}{more}); it must match exactly once. \
                     Include more surrounding context to make it unique.",
                    shown.join(", ")
                ));
            }
        }
    }
    spans.sort_by_key(|s| s.start);
    for w in spans.windows(2) {
        if w[1].start < w[0].end {
            return Err(format!(
                "edit {} and edit {} overlap in the original file; merge them into one edit.",
                w[0].idx + 1,
                w[1].idx + 1
            ));
        }
    }
    Ok((text, spans, normalize))
}

/// Apply edits to `original`. Returns the new content (line endings preserved).
pub fn apply_edits(original: &str, edits: &[Edit]) -> Result<String, String> {
    let (text, spans, normalize) = locate(original, edits)?;
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for s in &spans {
        out.push_str(&text[pos..s.start]);
        out.push_str(&s.new);
        pos = s.end;
    }
    out.push_str(&text[pos..]);
    Ok(if normalize {
        out.replace('\n', "\r\n")
    } else {
        out
    })
}

/// Line-level diff of one changed region: unchanged lines as context (`' '`), the rest as
/// `'-'`/`'+'`. An old_text of five lines with one changed showed all five as removed and
/// re-added, and models then spent turns hunting for line-ending damage that was not there.
fn line_ops<'a>(old: &[&'a str], new: &'a [String]) -> Vec<(char, &'a str)> {
    let pre = old
        .iter()
        .zip(new)
        .take_while(|(o, n)| **o == n.as_str())
        .count();
    let suf = old[pre..]
        .iter()
        .rev()
        .zip(new[pre..].iter().rev())
        .take_while(|(o, n)| **o == n.as_str())
        .count();
    let (o, n) = (&old[pre..old.len() - suf], &new[pre..new.len() - suf]);
    let mut ops: Vec<(char, &str)> = old[..pre].iter().map(|l| (' ', *l)).collect();
    if o.len() * n.len() <= 40_000 {
        // Longest common subsequence over the middle (small: one edit's lines).
        let mut t = vec![vec![0u16; n.len() + 1]; o.len() + 1];
        for i in (0..o.len()).rev() {
            for j in (0..n.len()).rev() {
                t[i][j] = if o[i] == n[j] {
                    t[i + 1][j + 1] + 1
                } else {
                    t[i + 1][j].max(t[i][j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < o.len() || j < n.len() {
            if i < o.len() && j < n.len() && o[i] == n[j] {
                ops.push((' ', o[i]));
                i += 1;
                j += 1;
            } else if i < o.len() && (j == n.len() || t[i + 1][j] >= t[i][j + 1]) {
                ops.push(('-', o[i]));
                i += 1;
            } else {
                ops.push(('+', &n[j]));
                j += 1;
            }
        }
    } else {
        ops.extend(o.iter().map(|l| ('-', *l)));
        ops.extend(n.iter().map(|l| ('+', l.as_str())));
    }
    ops.extend(old[old.len() - suf..].iter().map(|l| (' ', *l)));
    ops
}

/// Compact unified diff built from the edit regions (LF view of the file).
pub fn render_diff(original: &str, edits: &[Edit], path: &str) -> String {
    let Ok((text, spans, _)) = locate(original, edits) else {
        return String::new();
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let real_lines = if lines.last() == Some(&"") {
        lines.len() - 1
    } else {
        lines.len()
    };
    let mut starts = Vec::with_capacity(lines.len());
    let mut acc = 0;
    for l in &lines {
        starts.push(acc);
        acc += l.len() + 1;
    }
    let line_idx = |byte: usize| match starts.binary_search(&byte) {
        Ok(i) => i,
        Err(i) => i - 1,
    };

    // Group edits sharing/touching lines into changes: original lines [a..=b]
    // replaced by `new_lines`.
    struct Chg {
        a: usize,
        b: usize,
        new_lines: Vec<String>,
    }
    let mut chgs: Vec<Chg> = Vec::new();
    let mut i = 0;
    while i < spans.len() {
        let a = line_idx(spans[i].start);
        // Last original line touched by a span; a span that consumes a line's
        // trailing newline also touches the next line (when there is one).
        let end_line = |sp: &Span| {
            let mut l = line_idx(sp.end.saturating_sub(1).max(sp.start));
            if sp.end > sp.start && text.as_bytes()[sp.end - 1] == b'\n' && l + 1 < real_lines {
                l += 1;
            }
            l
        };
        let mut b = end_line(&spans[i]);
        let mut j = i;
        while j + 1 < spans.len() && line_idx(spans[j + 1].start) <= b {
            j += 1;
            b = b.max(end_line(&spans[j]));
        }
        let range_start = starts[a];
        let range_end = starts[b] + lines[b].len();
        let mut s = String::new();
        let mut pos = range_start;
        for sp in &spans[i..=j] {
            s.push_str(&text[pos..sp.start]);
            s.push_str(&sp.new);
            pos = sp.end;
        }
        if pos > range_end {
            // consumed the file's final newline; it is not part of any line
            if s.ends_with('\n') {
                s.pop();
            }
        } else {
            s.push_str(&text[pos..range_end]);
        }
        let new_lines = if s.is_empty() {
            Vec::new()
        } else {
            s.split('\n').map(String::from).collect()
        };
        chgs.push(Chg { a, b, new_lines });
        i = j + 1;
    }

    let mut out = format!("--- {path}\n+++ {path}\n");
    let mut body_lines = 0usize;
    let mut delta: isize = 0;
    let mut truncated = false;
    let mut i = 0;
    while i < chgs.len() {
        let mut j = i;
        while j + 1 < chgs.len() && chgs[j + 1].a <= chgs[j].b + 2 * DIFF_CONTEXT + 1 {
            j += 1;
        }
        let ctx_start = chgs[i].a.saturating_sub(DIFF_CONTEXT);
        let ctx_end = (chgs[j].b + DIFF_CONTEXT).min(real_lines.saturating_sub(1));
        let mut hunk = String::new();
        let (mut old_n, mut new_n) = (0usize, 0usize);
        let mut cur = ctx_start;
        for c in &chgs[i..=j] {
            while cur < c.a {
                hunk.push_str(&format!(" {}\n", lines[cur]));
                old_n += 1;
                new_n += 1;
                cur += 1;
            }
            for (op, l) in line_ops(&lines[c.a..=c.b], &c.new_lines) {
                hunk.push_str(&format!("{op}{l}\n"));
                old_n += usize::from(op != '+');
                new_n += usize::from(op != '-');
            }
            cur = c.b + 1;
        }
        while cur <= ctx_end && cur < real_lines {
            hunk.push_str(&format!(" {}\n", lines[cur]));
            old_n += 1;
            new_n += 1;
            cur += 1;
        }
        let old_start = ctx_start as isize + 1;
        let header = format!(
            "@@ -{old_start},{old_n} +{},{new_n} @@\n",
            old_start + delta
        );
        delta += new_n as isize - old_n as isize;
        let add = 1 + old_n.max(1) + new_n;
        if body_lines + add > DIFF_MAX_LINES
            || out.len() + header.len() + hunk.len() > DIFF_MAX_CHARS
        {
            truncated = true;
            break;
        }
        body_lines += hunk.lines().count() + 1;
        out.push_str(&header);
        out.push_str(&hunk);
        i = j + 1;
    }
    if truncated {
        out.push_str("... (diff truncated)\n");
    }
    out
}

pub fn edit_file_for_tool(
    path: &str,
    edits: &[Edit],
    work_dir: Option<&str>,
) -> Result<String, String> {
    let fail = |c: String| format!("Failed to edit file '{path}': {c}");
    // Resolve + validate (symlinks, `..`, work dir scope) BEFORE any read/write.
    let resolved = resolve_tool_path(path, work_dir).map_err(|e| fail(e.to_string()))?;
    let meta = fs::metadata(&resolved).map_err(|e| fail(e.to_string()))?;
    if !meta.is_file() {
        return Err(fail("not a regular file".into()));
    }
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return Err(fail(format!(
            "file is {} bytes, over the {} byte limit for edit_file",
            meta.len(),
            MAX_EDIT_FILE_BYTES
        )));
    }
    let bytes = fs::read(&resolved).map_err(|e| fail(e.to_string()))?;
    if let Some(why) = crate::file_ops::describe_non_text(&bytes) {
        return Err(fail(format!("{why}. No changes were made.")));
    }
    if bytes.contains(&0) {
        return Err(fail(
            "file looks binary (contains NUL bytes); refusing to edit".into(),
        ));
    }
    let original = String::from_utf8(bytes).map_err(|e| fail(e.to_string()))?;

    let updated =
        apply_edits(&original, edits).map_err(|e| fail(format!("{e} No changes were made.")))?;
    write_atomic(&resolved, &updated, &meta).map_err(|e| fail(e.to_string()))?;

    let diff = render_diff(&original, edits, path);
    Ok(format!(
        "Applied {} edit{} to {}\n{diff}",
        edits.len(),
        if edits.len() == 1 { "" } else { "s" },
        resolved.display()
    ))
}

fn write_atomic(path: &Path, content: &str, meta: &fs::Metadata) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.pipi-edit-{}.tmp", std::process::id()));
    let res = (|| {
        fs::write(&tmp, content)?;
        let _ = fs::set_permissions(&tmp, meta.permissions());
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub(super) fn register_edit_tool(registry: &mut ToolRegistry) {
    registry.register(
        "edit_file",
        Arc::new(|args| {
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let edits = parse_edits(&args).map_err(|e| anyhow::anyhow!("Invalid edit_file arguments: {e}"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            edit_file_for_tool(path, &edits, work_dir)
                .map(ToolHandlerOutput::success)
                .map_err(|e| anyhow::anyhow!(e))
        }),
        ToolMetadata {
            name: "edit_file".to_string(),
            description: "Edit an existing text file: replace old_text with new_text. old_text must appear exactly \
once in the file (add surrounding lines to make it unique) or nothing is changed; an empty new_text deletes. \
For several changes make several edit_file calls (they can go in one reply). Returns a diff. Use write_file to \
create or rewrite files.".to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File to edit"},
                    "old_text": {"type": "string", "description": "Exact text to find, unique in the file"},
                    "new_text": {"type": "string", "description": "Replacement (empty deletes)"}
                },
                "required": ["path"],
                // Flat on purpose: in bench runs (Haiku, 374 calls) half of the calls that used a
                // nested `edits` list arrived as a broken, cut-off string; none of the flat ones
                // did. A list sent anyway (`edits: [{old_text, new_text}]`) is still applied, so
                // other properties are let through and parse_edits checks the shape.
                "additionalProperties": true,
            }),
        },
    );
}

#[cfg(test)]
mod tests;
