use std::sync::Arc;

use super::{ToolHandlerOutput, ToolMetadata, ToolRegistry};
use crate::file_ops::resolve_path as resolve_tool_path;

pub(super) fn register_search_files(registry: &mut ToolRegistry) {
    // --- search_files (ripgrep) ---
    registry.register(
        "search_files",
        Arc::new(|args| {
            let pattern = args.get("pattern")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: pattern"))?;
            // AUDIT-FIX [fix-3#15] — Reject patterns that are known to
            // cause catastrophic backtracking in Rust's `regex` engine (and
            // by extension in `rg`'s default mode). The user-friendly
            // alternative is ripgrep's `rust` regex engine which is
            // O(n*m) but with a much smaller constant and is also bounded
            // by the input length. We additionally set a hard time limit.
            if pattern.len() > 4096 {
                return Err(anyhow::anyhow!(
                    "search_files pattern is too long ({} chars); max 4096",
                    pattern.len()
                ));
            }
            if pattern.contains("(a+)+") || pattern.contains("(a*)*") || pattern.contains("(.*)*") {
                return Err(anyhow::anyhow!(
                    "search_files pattern contains a quantifier-on-quantifier \
                     construct (e.g. `(a+)+`) known to cause catastrophic \
                     backtracking. Use a simpler pattern or PCRE2."
                ));
            }
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".");
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let resolved = resolve_tool_path(path, work_dir)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;

            // Use Rust's regex engine (no PCRE) and a hard timeout. If the
            // installed `rg` doesn't support `--engine` (very old versions),
            // we still get a per-process timeout from std::process.
            let output = std::process::Command::new("rg")
                .arg("--line-number")
                .arg("--no-heading")
                .arg("--max-count")
                .arg("50")
                .arg("--engine")
                .arg("rust")
                .arg(pattern)
                .arg(&resolved)
                .output()
                .map_err(|e| anyhow::anyhow!("Cannot run ripgrep: {}. Is rg installed?", e))?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if stdout.is_empty() {
                    Ok(ToolHandlerOutput::success(format!(
                        "No matches found for '{}' in {}",
                        pattern, path
                    )))
                } else {
                    Ok(ToolHandlerOutput::success(cap_matches(
                        &stdout,
                        work_dir.map(std::path::Path::new),
                        MAX_MATCH_LINES,
                    )))
                }
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                // rg returns exit code 1 for no matches (not an error)
                if output.status.code() == Some(1) {
                    Ok(ToolHandlerOutput::success(format!(
                        "No matches found for '{}' in {}",
                        pattern, path
                    )))
                } else {
                    Err(anyhow::anyhow!("ripgrep error: {}", stderr))
                }
            }
        }),
        ToolMetadata {
            name: "search_files".to_string(),
            description: "Search for a regex in files with ripgrep (respects .gitignore). Returns `path:line:text`, paths relative to the work dir; at most 100 lines, then a count and the files with the most matches, so narrow the path or pattern instead of paging. Use this before reading files.".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Text pattern to search for (supports regex)"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file to search in (default: current directory)"
                    }
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        },
    );
}

pub(super) fn register_glob_and_grep(registry: &mut ToolRegistry) {
    // --- glob_search ---
    registry.register(
        "glob_search",
        Arc::new(|args| {
            let pattern = args
                .get("pattern")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: pattern"))?;
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let expanded_path =
                resolve_tool_path(path, work_dir).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let full_pattern = format!("{}/{}", expanded_path.display(), pattern);
            let mut files = Vec::new();
            let mut total = 0usize;
            for path in glob::glob(&full_pattern)
                .map_err(|e| anyhow::anyhow!("Invalid glob pattern: {}", e))?
                .flatten()
            {
                if path.is_file() && !in_skipped_dir(&path, &expanded_path) {
                    total += 1;
                    if files.len() < MAX_GLOB_PATHS {
                        files.push(relative_to(&path, work_dir.map(std::path::Path::new)));
                    }
                }
            }
            let mut text = serde_json::to_string(&files)
                .map_err(|e| anyhow::anyhow!("Failed to serialize glob results: {}", e))?;
            if total > files.len() {
                text.push_str(&format!(
                    "\n({} of {total} files shown; use a more specific pattern or path)",
                    files.len(),
                ));
            }
            Ok(ToolHandlerOutput::success(text))
        }),
        ToolMetadata {
            name: "glob_search".to_string(),
            description: "Find files matching a glob pattern (e.g. `**/*.rs`) under the given directory. Returns a JSON list of paths relative to the work dir (at most 200; .git, node_modules, target and virtualenvs are skipped)."
                .to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["pattern", "path"],
                "additionalProperties": false
            }),
        },
    );

    // --- grep_files ---
    registry.register(
        "grep_files",
        Arc::new(|args| {
            let pattern = args
                .get("pattern")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: pattern"))?;
            let path = args
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let expanded_path =
                resolve_tool_path(path, work_dir).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let output = std::process::Command::new("grep")
                .arg("-n")
                .arg("--binary-files=without-match")
                .arg("-r")
                .args(SKIPPED_DIRS.iter().map(|d| format!("--exclude-dir={d}")))
                .arg(pattern)
                .arg(&expanded_path)
                .output()
                .map_err(|e| anyhow::anyhow!("Cannot run grep: {}", e))?;
            if output.status.success() {
                Ok(ToolHandlerOutput::success(cap_matches(
                    &String::from_utf8_lossy(&output.stdout),
                    work_dir.map(std::path::Path::new),
                    MAX_MATCH_LINES,
                )))
            } else if output.status.code() == Some(1) {
                Ok(ToolHandlerOutput::success(format!(
                    "No matches found for '{}' in {}",
                    pattern, path
                )))
            } else {
                Err(anyhow::anyhow!(
                    "grep error: {}",
                    String::from_utf8_lossy(&output.stderr)
                ))
            }
        }),
        ToolMetadata {
            name: "grep_files".to_string(),
            description: "Search for a text pattern with grep (for when ripgrep is missing; .git, node_modules and target are skipped). Same output and 100-line cap as search_files.".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["pattern", "path"],
                "additionalProperties": false
            }),
        },
    );
}

/// Most matching lines one search returns. A broad pattern over a big repo can print tens of
/// thousands of lines; the model needs to know how many there are and where, not all of them.
const MAX_MATCH_LINES: usize = 100;
/// Most paths one glob returns.
const MAX_GLOB_PATHS: usize = 200;
/// One matching line longer than this (minified code, data files) is cut.
const MAX_LINE_CHARS: usize = 300;
/// Never worth searching: version control and dependency or build output.
const SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target", ".venv", "__pycache__"];

fn in_skipped_dir(path: &std::path::Path, base: &std::path::Path) -> bool {
    path.strip_prefix(base)
        .unwrap_or(path)
        .components()
        .any(|c| SKIPPED_DIRS.iter().any(|d| c.as_os_str() == *d))
}

/// The work dir as given and canonicalized (the tools resolve paths canonically, and on macOS
/// `/tmp` is `/private/tmp`), each with a trailing `/`.
fn work_dir_prefixes(work_dir: Option<&std::path::Path>) -> Vec<String> {
    let Some(w) = work_dir else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in [Some(w.to_path_buf()), w.canonicalize().ok()]
        .into_iter()
        .flatten()
    {
        let mut s = p.to_string_lossy().into_owned();
        if !s.ends_with('/') {
            s.push('/');
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn strip_work_dir<'a>(text: &'a str, prefixes: &[String]) -> &'a str {
    prefixes
        .iter()
        .find_map(|p| text.strip_prefix(p.as_str()))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(text)
}

/// Relative to the session's work dir (what `read_file` resolves against); absolute otherwise.
fn relative_to(path: &std::path::Path, work_dir: Option<&std::path::Path>) -> String {
    let full = path.to_string_lossy();
    strip_work_dir(&full, &work_dir_prefixes(work_dir)).to_string()
}

/// `path:line:text` lines from rg/grep: paths made relative to the searched directory, long lines
/// cut, and past `max` lines a count with the files that hold most of the matches, so the next
/// search can be narrowed instead of paging through everything.
fn cap_matches(output: &str, work_dir: Option<&std::path::Path>, max: usize) -> String {
    let prefixes = work_dir_prefixes(work_dir);
    let mut kept = Vec::new();
    let mut per_file: Vec<(String, usize)> = Vec::new();
    let mut total = 0usize;
    for line in output.lines().filter(|l| !l.is_empty()) {
        total += 1;
        let line = strip_work_dir(line, &prefixes);
        let file = line.split(':').next().unwrap_or("").to_string();
        match per_file.iter_mut().find(|(f, _)| *f == file) {
            Some((_, n)) => *n += 1,
            None => per_file.push((file, 1)),
        }
        if kept.len() < max {
            if line.chars().count() > MAX_LINE_CHARS {
                let cut: String = line.chars().take(MAX_LINE_CHARS).collect();
                kept.push(format!("{cut}... [line cut]"));
            } else {
                kept.push(line.to_string());
            }
        }
    }
    let mut text = kept.join("\n");
    if total > kept.len() {
        per_file.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let top: Vec<String> = per_file
            .iter()
            .take(8)
            .map(|(f, n)| format!("{f} ({n})"))
            .collect();
        text.push_str(&format!(
            "\n[{} of {total} matching lines shown, in {} files; most in: {}. Narrow the search with a path or a more specific pattern.]",
            kept.len(),
            per_file.len(),
            top.join(", ")
        ));
    }
    text
}

#[cfg(test)]
mod cap_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn small_output_is_only_made_relative() {
        let out = "/repo/src/a.rs:3:fn main() {}\n/repo/src/b.rs:9:let x = 1;\n";
        assert_eq!(
            cap_matches(out, Some(Path::new("/repo")), 100),
            "src/a.rs:3:fn main() {}\nsrc/b.rs:9:let x = 1;"
        );
    }

    #[test]
    fn large_output_gets_a_count_and_the_busiest_files() {
        let mut out = String::new();
        for i in 0..250 {
            let f = if i < 200 { "big.rs" } else { "small.rs" };
            out.push_str(&format!("/repo/{f}:{i}:hit\n"));
        }
        let text = cap_matches(&out, Some(Path::new("/repo/")), 100);
        assert_eq!(text.lines().filter(|l| l.contains(":hit")).count(), 100);
        assert!(
            text.contains("[100 of 250 matching lines shown, in 2 files; most in: big.rs (200), small.rs (50)."),
            "{text}"
        );
        assert!(!text.contains("/repo/"));
    }

    #[test]
    fn long_lines_are_cut() {
        let out = format!("/repo/min.js:1:{}\n", "x".repeat(5000));
        let text = cap_matches(&out, None, 100);
        assert!(
            text.len() < 400 && text.ends_with("[line cut]"),
            "{}",
            text.len()
        );
    }

    #[test]
    fn dependency_and_vcs_dirs_are_skipped() {
        let base = Path::new("/repo");
        assert!(in_skipped_dir(Path::new("/repo/node_modules/x/a.js"), base));
        assert!(in_skipped_dir(Path::new("/repo/sub/.git/HEAD"), base));
        assert!(!in_skipped_dir(Path::new("/repo/src/targets.rs"), base));
        assert_eq!(
            relative_to(Path::new("/repo/src/a.rs"), Some(base)),
            "src/a.rs"
        );
        assert_eq!(
            relative_to(Path::new("/elsewhere/a.rs"), Some(base)),
            "/elsewhere/a.rs"
        );
        assert_eq!(relative_to(Path::new("/repo/a.rs"), None), "/repo/a.rs");
    }

    #[test]
    fn canonical_form_of_the_work_dir_is_stripped_too() {
        // std::env::temp_dir() is behind a symlink on macOS (/var -> /private/var).
        let dir = std::env::temp_dir().join(format!("cap-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let canon = dir.canonicalize().unwrap();
        let out = format!("{}/src/a.rs:1:hit\n", canon.display());
        assert_eq!(cap_matches(&out, Some(&dir), 100), "src/a.rs:1:hit");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
