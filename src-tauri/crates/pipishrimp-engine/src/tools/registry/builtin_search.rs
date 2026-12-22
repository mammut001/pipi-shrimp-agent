use std::sync::Arc;

use super::{ToolHandlerOutput, ToolMetadata, ToolRegistry};
use crate::file_ops::resolve_path as resolve_tool_path;
use crate::models::ToolExecutionStatus;
use crate::tools::process_manager::{spawn_managed_command, wait_for_managed_process, SpawnError};
use crate::tools::ToolTerminalStatus;

const SEARCH_TIMEOUT_SECS: u64 = 30;

enum SearchOutcome {
    Finished(std::process::Output),
    TimedOut(std::process::Output),
    Cancelled,
}

enum SearchRunError {
    NotFound,
    Failed(String),
}

fn cancelled_output() -> ToolHandlerOutput {
    ToolHandlerOutput::terminal(
        "cancelled",
        ToolTerminalStatus::Cancelled,
        Some("cancelled".to_string()),
    )
}

fn timed_out_output(content: String) -> ToolHandlerOutput {
    ToolHandlerOutput::terminal(
        content,
        ToolTerminalStatus::TimedOut,
        Some("timed_out".to_string()),
    )
}

fn format_timed_out_search(
    stdout: &str,
    work_dir: Option<&std::path::Path>,
    timeout_secs: u64,
    per_file_cap: Option<usize>,
) -> String {
    let msg = format!(
        "[search timed out after {timeout_secs}s and was stopped; results may be incomplete. Narrow the path or pattern.]"
    );
    if stdout.is_empty() {
        msg
    } else {
        format!(
            "{}\n{msg}",
            cap_matches(stdout, work_dir, MAX_MATCH_LINES, per_file_cap)
        )
    }
}

fn run_search_command(
    program: &str,
    args: &[String],
    execution_id: Option<&str>,
    timeout_secs: u64,
) -> Result<SearchOutcome, SearchRunError> {
    run_search_command_in(None, program, args, execution_id, timeout_secs)
}

fn run_search_command_in(
    cwd: Option<&str>,
    program: &str,
    args: &[String],
    execution_id: Option<&str>,
    timeout_secs: u64,
) -> Result<SearchOutcome, SearchRunError> {
    let handle = match spawn_managed_command(program, args, cwd, execution_id, None) {
        Ok(h) => h,
        Err(SpawnError::Cancelled) => return Ok(SearchOutcome::Cancelled),
        Err(SpawnError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SearchRunError::NotFound);
        }
        Err(SpawnError::Io(e)) => return Err(SearchRunError::Failed(e.to_string())),
    };
    match wait_for_managed_process(handle, timeout_secs) {
        Ok(managed) => match managed.status {
            ToolExecutionStatus::Cancelled => Ok(SearchOutcome::Cancelled),
            ToolExecutionStatus::TimedOut => Ok(SearchOutcome::TimedOut(managed.output)),
            _ => Ok(SearchOutcome::Finished(managed.output)),
        },
        Err(e) => Err(SearchRunError::Failed(e.to_string())),
    }
}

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
            let roots = search_roots(path, &resolved, work_dir);
            if let [only] = &roots[..] {
                if !only.exists() {
                    return Err(missing_path(path, only));
                }
            }

            let glob = args.get("glob").and_then(|v| v.as_str()).filter(|g| !g.trim().is_empty());
            let execution_id = args
                .get("executionId")
                .and_then(|v| v.as_str())
                .or_else(|| args.get("execution_id").and_then(|v| v.as_str()));

            // ripgrep matches a `--glob` with a `/` against paths below its own cwd, which
            // under `serve` has nothing to do with the project.
            let cwd = work_dir
                .and_then(|w| crate::file_ops::expand_home(w).canonicalize().ok())
                .or_else(|| {
                    let first = roots.first()?;
                    let dir = if first.is_dir() { Some(first.as_path()) } else { first.parent() };
                    dir.map(std::path::Path::to_path_buf)
                })
                .map(|p| p.to_string_lossy().into_owned());
            let in_git_dir = roots
                .iter()
                .any(|r| r.components().any(|c| c.as_os_str() == ".git"));

            // ripgrep's default engine is the linear-time Rust regex engine (there is no
            // `--engine rust`: that value made every search fail). Without ripgrep the same
            // search runs through grep.
            let build_rg_args = |fixed: bool, multiline: bool| -> Vec<String> {
                let mut cmd_args = Vec::new();
                if multiline {
                    cmd_args.push("--multiline".to_string());
                }
                cmd_args.push("--line-number".to_string());
                cmd_args.push("--no-heading".to_string());
                cmd_args.push("--color=never".to_string());
                cmd_args.push("--hidden".to_string());
                cmd_args.push("--max-count".to_string());
                cmd_args.push(RG_MAX_COUNT.to_string());
                if fixed {
                    cmd_args.push("--fixed-strings".to_string());
                }
                if let Some(g) = glob {
                    cmd_args.push("--glob".to_string());
                    cmd_args.push(anchored_glob(g));
                }
                // After the user's glob: the last matching one wins.
                if !in_git_dir {
                    cmd_args.push("--glob".to_string());
                    cmd_args.push("!.git".to_string());
                }
                cmd_args.push("--".to_string());
                cmd_args.push(pattern.to_string());
                for root in &roots {
                    cmd_args.push(root.to_string_lossy().into_owned());
                }
                cmd_args
            };
            // A pattern with `\n` in it is meant to match across lines.
            let rg = |fixed: bool| {
                match run_search_command_in(
                    cwd.as_deref(),
                    "rg",
                    &build_rg_args(fixed, false),
                    execution_id,
                    SEARCH_TIMEOUT_SECS,
                ) {
                    Ok(SearchOutcome::Finished(o))
                        if o.status.code() == Some(2)
                            && String::from_utf8_lossy(&o.stderr).contains("--multiline") =>
                    {
                        run_search_command_in(
                            cwd.as_deref(),
                            "rg",
                            &build_rg_args(fixed, true),
                            execution_id,
                            SEARCH_TIMEOUT_SECS,
                        )
                    }
                    other => other,
                }
            };
            let mut plain = false;
            let outcome = match rg(false) {
                // `foo(` or `{` meant as text: search for it as written instead of failing.
                Ok(SearchOutcome::Finished(o))
                    if o.status.code() == Some(2)
                        && String::from_utf8_lossy(&o.stderr).contains("regex parse error") =>
                {
                    plain = true;
                    match rg(true) {
                        Ok(res) => res,
                        Err(SearchRunError::NotFound) => {
                            return Err(anyhow::anyhow!("Cannot run ripgrep: not found"));
                        }
                        Err(SearchRunError::Failed(e)) => {
                            return Err(anyhow::anyhow!("Cannot run ripgrep: {e}"));
                        }
                    }
                }
                Ok(res) => res,
                Err(SearchRunError::NotFound) => {
                    return grep_search_managed(
                        pattern,
                        path,
                        &roots,
                        work_dir,
                        glob,
                        execution_id,
                        SEARCH_TIMEOUT_SECS,
                    )
                    .map(|mut out| {
                        if out.status == ToolTerminalStatus::Success {
                            if let Some(n) = grep_note_once(work_dir) {
                                out.content = format!("{}\n{n}", out.content);
                            }
                        }
                        out
                    });
                }
                Err(SearchRunError::Failed(e)) => {
                    return Err(anyhow::anyhow!("Cannot run ripgrep: {e}"));
                }
            };

            let note = |t: String| if plain { format!("{t}\n{PLAIN_NOTE}") } else { t };
            let output = match outcome {
                SearchOutcome::Cancelled => return Ok(cancelled_output()),
                SearchOutcome::TimedOut(output) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    return Ok(timed_out_output(note(format_timed_out_search(
                        &stdout,
                        work_dir.map(std::path::Path::new),
                        SEARCH_TIMEOUT_SECS,
                        Some(RG_MAX_COUNT),
                    ))));
                }
                SearchOutcome::Finished(output) => output,
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Exit 2 also means "some file could not be read"; the rest was searched.
            let partial = output.status.code() == Some(2)
                && (!output.stdout.is_empty() || only_io_errors(&stderr));
            if output.status.success() || output.status.code() == Some(1) || partial {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let mut text = if stdout.is_empty() {
                    no_matches(pattern, path)
                } else {
                    cap_matches(
                        &stdout,
                        work_dir.map(std::path::Path::new),
                        MAX_MATCH_LINES,
                        Some(RG_MAX_COUNT),
                    )
                };
                // One file searched: ripgrep prints no file names, so the count per file
                // above cannot see its cap.
                if resolved.is_file()
                    && stdout.lines().filter(|l| !l.is_empty()).count() >= RG_MAX_COUNT
                {
                    text.push_str(&format!(
                        "\n[at most {RG_MAX_COUNT} matches per file are searched; this file may have more. Search it with a narrower pattern.]"
                    ));
                }
                if partial {
                    text.push_str(&unreadable_note(&stderr, work_dir));
                }
                Ok(ToolHandlerOutput::success(note(text)))
            } else {
                Err(anyhow::anyhow!("ripgrep error: {}", stderr))
            }
        }),
        ToolMetadata {
            name: "search_files".to_string(),
            description: "Search for a regex in files with ripgrep (respects .gitignore; hidden files included, .git not). Returns `path:line:text`, paths relative to the work dir; at most 100 lines, then a count and the files with the most matches, so narrow the path or pattern instead of paging. Use this before reading files.".to_string(),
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
                    },
                    "glob": {
                        "type": "string",
                        "description": "Only files matching this glob, e.g. `*.rs` or `src/**/*.ts`"
                    },
                    // Set by the runtime so a running search can be cancelled; the model never needs it.
                    "executionId": { "type": "string" }
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        },
    );
}

/// What a search runs over: the path as given, or its parts when the path does not exist but is
/// several existing paths separated by spaces (models write `"tests docs"`).
fn search_roots(
    path: &str,
    resolved: &std::path::Path,
    work_dir: Option<&str>,
) -> Vec<std::path::PathBuf> {
    if !resolved.exists() {
        let parts: Vec<_> = path
            .split_whitespace()
            .map(|p| resolve_tool_path(p, work_dir).ok().filter(|r| r.exists()))
            .collect();
        if parts.len() > 1 {
            if let Some(all) = parts.into_iter().collect::<Option<Vec<_>>>() {
                return all;
            }
        }
    }
    vec![resolved.to_path_buf()]
}

/// A glob with a folder in it also matches below any folder, so `src/**/*.ts` works whether it is
/// meant from the work dir or from the searched folder.
fn anchored_glob(glob: &str) -> String {
    let (not, body) = match glob.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", glob),
    };
    let body = body.strip_prefix("./").unwrap_or(body);
    if !body.contains('/') || body.starts_with('/') || body.starts_with("**/") {
        format!("{not}{body}")
    } else {
        format!("{not}**/{body}")
    }
}

/// Most patterns one brace glob may expand to.
const MAX_BRACE_PATTERNS: usize = 100;

/// The first `{a,b}` group: where it opens, its top-level commas and where it closes. Braces
/// without a comma, or inside `[...]`, are literal.
fn brace_group(pattern: &str) -> Option<(usize, Vec<usize>, usize)> {
    let bytes = pattern.as_bytes();
    let after_class = |i: usize| {
        (i + 2..bytes.len())
            .find(|&j| bytes[j] == b']')
            .map_or(i + 1, |j| j + 1)
    };
    let mut open = 0;
    while open < bytes.len() {
        if bytes[open] == b'[' {
            open = after_class(open);
            continue;
        }
        if bytes[open] == b'{' {
            let (mut depth, mut commas, mut i) = (0usize, Vec::new(), open);
            while i < bytes.len() {
                match bytes[i] {
                    b'[' => {
                        i = after_class(i);
                        continue;
                    }
                    b'{' => depth += 1,
                    b',' if depth == 1 => commas.push(i),
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            if !commas.is_empty() {
                                return Some((open, commas, i));
                            }
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        open += 1;
    }
    None
}

/// `*.{ts,tsx}` as `*.ts` and `*.tsx`: neither the glob crate nor `grep --include` reads braces.
fn expand_braces(pattern: &str) -> anyhow::Result<Vec<String>> {
    let mut todo = vec![pattern.to_string()];
    let mut done = Vec::new();
    while let Some(p) = todo.pop() {
        let Some((open, commas, close)) = brace_group(&p) else {
            done.push(p);
            continue;
        };
        let cuts: Vec<usize> = std::iter::once(open)
            .chain(commas)
            .chain(std::iter::once(close))
            .collect();
        // Reversed, so that they are popped in the order written.
        for w in cuts.windows(2).rev() {
            todo.push(format!(
                "{}{}{}",
                &p[..open],
                &p[w[0] + 1..w[1]],
                &p[close + 1..]
            ));
        }
        if todo.len() + done.len() > MAX_BRACE_PATTERNS {
            return Err(anyhow::anyhow!(
                "Glob has too many brace alternatives (max {MAX_BRACE_PATTERNS})"
            ));
        }
    }
    Ok(done)
}

/// Stderr of rg/grep that only names paths it could not read (no usage or pattern error).
fn only_io_errors(stderr: &str) -> bool {
    let mut lines = stderr.lines().filter(|l| !l.trim().is_empty()).peekable();
    lines.peek().is_some() && lines.all(is_io_error)
}

fn is_io_error(line: &str) -> bool {
    line.contains("Permission denied") || line.contains("(os error ")
}

fn unreadable_note(stderr: &str, work_dir: Option<&str>) -> String {
    let line = stderr.lines().find(|l| is_io_error(l)).unwrap_or("");
    let line = line
        .strip_prefix("rg: ")
        .or_else(|| line.strip_prefix("grep: "))
        .unwrap_or(line);
    let shown = strip_work_dir(line, &work_dir_prefixes(work_dir.map(std::path::Path::new)));
    format!("\n[some paths could not be read and were not searched; first: {shown}]")
}

/// Lists the files matching `pattern` below `expanded_path` as a JSON array of paths.
fn glob_files(
    pattern: &str,
    expanded_path: &std::path::Path,
    work_dir: Option<&str>,
) -> anyhow::Result<String> {
    // Canonicalize once so glob results with `..` or symlinks stay inside `work_dir`.
    let scope_root = work_dir.map(|w| {
        let expanded = crate::file_ops::expand_home(w);
        expanded.canonicalize().unwrap_or(expanded)
    });
    // A set: several brace alternatives can match the same file.
    let mut found = std::collections::BTreeSet::new();
    let mut saw_dir = false;
    for pattern in expand_braces(pattern)? {
        // The glob crate matches a trailing `**` to directories only, and only files are kept,
        // so `dir/**` would find nothing: read it as `dir/**/*`.
        let trimmed = pattern.trim_end_matches(['/', '\\']);
        let effective = if trimmed == "**" || trimmed.ends_with("/**") || trimmed.ends_with("\\**")
        {
            format!("{trimmed}/*")
        } else {
            pattern.clone()
        };
        // The folder is literal: `src/app/[slug]` must not become a character class.
        let full_pattern = format!("{}/{}", escape_glob_folder(expanded_path), effective);
        for path in glob::glob(&full_pattern)
            .map_err(|e| anyhow::anyhow!("Invalid glob pattern: {}", e))?
            .flatten()
        {
            // Skipped dirs (target, node_modules, ...) do not count: they are left out on purpose.
            if in_skipped_dir(&path, expanded_path, &pattern) {
                continue;
            }
            if let Some(root) = scope_root.as_deref() {
                if !crate::path_security::is_within_dir(&path, root) {
                    continue;
                }
            }
            saw_dir |= path.is_dir();
            if path.is_file() {
                found.insert(path);
            }
        }
    }
    let total = found.len();
    let files: Vec<String> = found
        .iter()
        .take(MAX_GLOB_PATHS)
        .map(|p| relative_to(p, work_dir.map(std::path::Path::new)))
        .collect();
    let mut text = serde_json::to_string(&files)
        .map_err(|e| anyhow::anyhow!("Failed to serialize glob results: {}", e))?;
    if total > files.len() {
        text.push_str(&format!(
            "\n({} of {total} files shown; use a more specific pattern or path)",
            files.len(),
        ));
    }
    // Only directories matched (e.g. `src/tools`): say how to reach the files inside, so the
    // model does not take `[]` to mean the directory is empty.
    if files.is_empty() && saw_dir {
        text.push_str(
            "\n(no files; a pattern ending in a directory matches nothing, use dir/**/* or dir/*.ext)",
        );
    }
    Ok(text)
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
            if !expanded_path.exists() {
                return Err(missing_path(path, &expanded_path));
            }
            let text = glob_files(pattern, &expanded_path, work_dir)?;
            Ok(ToolHandlerOutput::success(text))
        }),
        ToolMetadata {
            name: "glob_search".to_string(),
            description: "Find files matching a glob pattern (e.g. `**/*.{ts,tsx}`) under the given directory. Returns a JSON list of paths relative to the work dir (at most 200; .git, node_modules, target and virtualenvs are skipped)."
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
            let execution_id = args
                .get("executionId")
                .and_then(|v| v.as_str())
                .or_else(|| args.get("execution_id").and_then(|v| v.as_str()));
            let expanded_path =
                resolve_tool_path(path, work_dir).map_err(|e| anyhow::anyhow!(e.to_string()))?;
            if !expanded_path.exists() {
                return Err(missing_path(path, &expanded_path));
            }
            grep_search_managed(
                pattern,
                path,
                &[expanded_path],
                work_dir,
                None,
                execution_id,
                SEARCH_TIMEOUT_SECS,
            )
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
                    "path": { "type": "string" },
                    // Set by the runtime so a running search can be cancelled; the model never needs it.
                    "executionId": { "type": "string" }
                },
                "required": ["pattern", "path"],
                "additionalProperties": false
            }),
        },
    );
}

/// Most matching lines one search returns. A broad pattern over a big repo can print tens of
/// thousands of lines; the model needs to know how many there are and where, not all of them.
/// The folder as the literal prefix of a glob: `[`, `]`, `*` and `?` in its names are escaped,
/// but not the `?` of a Windows verbatim prefix (`\\?\` first), which glob must still read.
fn escape_glob_folder(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    let (prefix, rest) = match s.strip_prefix("\\\\?\\") {
        Some(r) => ("\\\\?\\", r),
        None => ("", s.as_str()),
    };
    format!("{prefix}{}", glob::Pattern::escape(rest))
}

const MAX_MATCH_LINES: usize = 100;
/// Matches ripgrep reports per file (`--max-count`).
const RG_MAX_COUNT: usize = 50;
/// Most paths one glob returns.
const MAX_GLOB_PATHS: usize = 200;
/// One matching line longer than this (minified code, data files) is cut.
const MAX_LINE_CHARS: usize = 300;
/// Never worth searching: version control and dependency or build output.
const SKIPPED_DIRS: &[&str] = &[".git", "node_modules", "target", ".venv", "__pycache__"];

/// Below `base`, inside a dependency/VCS dir that the glob `pattern` does not name itself
/// (`node_modules/react/package.json` still finds that file; `**/*.js` skips node_modules).
fn in_skipped_dir(path: &std::path::Path, base: &std::path::Path, pattern: &str) -> bool {
    let named: Vec<&str> = pattern.split(['/', '\\']).collect();
    path.strip_prefix(base)
        .unwrap_or(path)
        .components()
        .any(|c| {
            SKIPPED_DIRS
                .iter()
                .any(|d| c.as_os_str() == *d && !named.contains(d))
        })
}

fn no_matches(pattern: &str, path: &str) -> String {
    format!("No matches found for '{pattern}' in {path}")
}

/// Added when a pattern was not a valid regex and was searched for as plain text.
const PLAIN_NOTE: &str = "(not a valid regex: searched for the text as written)";

/// ripgrep's shorthand classes in grep's POSIX syntax (`\d` is not ERE; outside `[...]` only).
fn posix_classes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(k) if !in_class && "dDsSwW".contains(k) => out.push_str(match k {
                    'd' => "[0-9]",
                    'D' => "[^0-9]",
                    's' => "[[:space:]]",
                    'S' => "[^[:space:]]",
                    'w' => "[[:alnum:]_]",
                    _ => "[^[:alnum:]_]",
                }),
                Some(k) => {
                    out.push('\\');
                    out.push(k);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push(c);
                // `[]...]` and `[^]...]`: a leading `]` is part of the class.
                let rest = chars.as_str();
                let lead = if rest.starts_with("^]") {
                    2
                } else {
                    usize::from(rest.starts_with(']'))
                };
                out.push_str(&rest[..lead]);
                chars = rest[lead..].chars();
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// `grep -rnE` with the same output shape and cap as ripgrep's: extended regex, as close to
/// ripgrep's syntax as grep gets (basic regex read `a|b` as text and `\(` as a group). Dependency
/// and VCS dirs are excluded, except the one being searched (grep would otherwise skip the
/// starting dir itself).
#[cfg(test)]
fn grep_search(
    pattern: &str,
    path: &str,
    targets: &[std::path::PathBuf],
    work_dir: Option<&str>,
    glob: Option<&str>,
) -> anyhow::Result<String> {
    grep_search_managed(
        pattern,
        path,
        targets,
        work_dir,
        glob,
        None,
        SEARCH_TIMEOUT_SECS,
    )
    .map(|out| out.content)
}

fn grep_search_managed(
    pattern: &str,
    path: &str,
    targets: &[std::path::PathBuf],
    work_dir: Option<&str>,
    glob: Option<&str>,
    execution_id: Option<&str>,
    timeout_secs: u64,
) -> anyhow::Result<ToolHandlerOutput> {
    // A skipped folder (node_modules, ...) the search was pointed at is searched.
    let own: Vec<&str> = targets
        .iter()
        .filter_map(|t| t.file_name().and_then(|n| n.to_str()))
        .collect();
    // grep matches --include/--exclude against the file name only. An excluding glob with a
    // folder cannot be said that way, and is left out rather than hiding too much.
    let mut filters = Vec::new();
    if let Some(g) = glob {
        let (flag, body) = match g.strip_prefix('!') {
            Some(rest) => ("--exclude", rest),
            None => ("--include", g),
        };
        for p in expand_braces(body)? {
            if flag == "--include" || !p.contains('/') {
                let name = p.rsplit('/').next().unwrap_or(&p);
                filters.push(format!("{flag}={name}"));
            }
        }
    }
    // A worktree's `.git` is a file. After the includes: the last matching filter wins.
    if !own.contains(&".git") {
        filters.push("--exclude=.git".to_string());
    }
    let grep = |fixed: bool| {
        let mut cmd_args = vec![
            "-n".to_string(),
            "--binary-files=without-match".to_string(),
            "-r".to_string(),
            if fixed { "-F" } else { "-E" }.to_string(),
        ];
        for dir in SKIPPED_DIRS.iter().filter(|d| !own.contains(d)) {
            cmd_args.push(format!("--exclude-dir={dir}"));
        }
        cmd_args.extend(filters.iter().cloned());
        let pat = if fixed {
            pattern.to_string()
        } else {
            posix_classes(pattern)
        };
        cmd_args.push("-e".to_string());
        cmd_args.push(pat);
        cmd_args.push("--".to_string());
        for target in targets {
            cmd_args.push(target.to_string_lossy().into_owned());
        }
        run_search_command("grep", &cmd_args, execution_id, timeout_secs).map_err(|e| match e {
            SearchRunError::NotFound => anyhow::anyhow!("Cannot run grep: not found"),
            SearchRunError::Failed(msg) => anyhow::anyhow!("Cannot run grep: {msg}"),
        })
    };
    let mut plain = false;
    let mut output = match grep(false)? {
        SearchOutcome::Cancelled => return Ok(cancelled_output()),
        SearchOutcome::TimedOut(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Ok(timed_out_output(format_timed_out_search(
                &stdout,
                work_dir.map(std::path::Path::new),
                timeout_secs,
                None,
            )));
        }
        SearchOutcome::Finished(out) => out,
    };
    // Exit 2 with nothing found: most likely the pattern (`foo(`, `{`), so search it as text.
    // A missing path fails the same way again and is reported below.
    let unreadable_only =
        |o: &std::process::Output| only_io_errors(&String::from_utf8_lossy(&o.stderr));
    if output.status.code() == Some(2) && output.stdout.is_empty() && !unreadable_only(&output) {
        match grep(true)? {
            SearchOutcome::Cancelled => return Ok(cancelled_output()),
            SearchOutcome::TimedOut(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                return Ok(timed_out_output(format_timed_out_search(
                    &stdout,
                    work_dir.map(std::path::Path::new),
                    timeout_secs,
                    None,
                )));
            }
            SearchOutcome::Finished(fixed)
                if fixed.status.code() != Some(2)
                    || !fixed.stdout.is_empty()
                    || unreadable_only(&fixed) =>
            {
                output = fixed;
                plain = true;
            }
            SearchOutcome::Finished(_) => {}
        }
    }
    let note = |t: String| {
        if plain {
            format!("{t}\n{PLAIN_NOTE}")
        } else {
            t
        }
    };
    // Exit 2 with matches, or with nothing but unreadable paths: the rest was searched.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let partial =
        output.status.code() == Some(2) && (!output.stdout.is_empty() || only_io_errors(&stderr));
    if output.status.success() || output.status.code() == Some(1) || partial {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut text = if stdout.is_empty() {
            no_matches(pattern, path)
        } else {
            cap_matches(
                &stdout,
                work_dir.map(std::path::Path::new),
                MAX_MATCH_LINES,
                None,
            )
        };
        if partial {
            text.push_str(&unreadable_note(&stderr, work_dir));
        }
        Ok(ToolHandlerOutput::success(note(text)))
    } else {
        Err(anyhow::anyhow!("grep error: {}", stderr))
    }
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
        let s = p.to_string_lossy().into_owned();
        let s = s.trim_end_matches(['/', '\\']);
        // rg/grep print `/` on Unix and `\` on Windows.
        for sep in ['/', std::path::MAIN_SEPARATOR] {
            let with = format!("{s}{sep}");
            if !out.contains(&with) {
                out.push(with);
            }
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

/// The file of a `path:line:text` match: up to the first `:<digits>:` (a Windows drive letter or
/// a `:` in a file name stays part of the path).
fn match_file(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while let Some(off) = line[i..].find(':') {
        let colon = i + off;
        let digits = bytes[colon + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits > 0 && bytes.get(colon + 1 + digits) == Some(&b':') {
            return &line[..colon];
        }
        i = colon + 1;
    }
    line
}

/// `path:line:text` lines from rg/grep: paths made relative to the searched directory, long lines
/// cut, and past `max` lines a count with the files that hold most of the matches, so the next
/// search can be narrowed instead of paging through everything.
fn cap_matches(
    output: &str,
    work_dir: Option<&std::path::Path>,
    max: usize,
    per_file_cap: Option<usize>,
) -> String {
    let prefixes = work_dir_prefixes(work_dir);
    let mut kept = Vec::new();
    let mut per_file: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut total = 0usize;
    for line in output.lines().filter(|l| !l.is_empty()) {
        total += 1;
        let line = strip_work_dir(line, &prefixes);
        *per_file.entry(match_file(line)).or_insert(0) += 1;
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
    // ripgrep stops each file at `per_file_cap` matches: a file that reached it has more.
    if let Some(cap) = per_file_cap {
        let mut full: Vec<&str> = per_file
            .iter()
            .filter(|(_, n)| **n >= cap)
            .map(|(f, _)| *f)
            .collect();
        if !full.is_empty() {
            full.sort();
            text.push_str(&format!(
                "\n[at most {cap} matches per file are searched; these may have more: {}. Search that file with a narrower pattern.]",
                full.into_iter().take(8).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    if total > kept.len() {
        let mut per_file: Vec<(&str, usize)> = per_file.into_iter().collect();
        per_file.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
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
            cap_matches(out, Some(Path::new("/repo")), 100, None),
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
        let text = cap_matches(&out, Some(Path::new("/repo/")), 100, None);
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
        let text = cap_matches(&out, None, 100, None);
        assert!(
            text.len() < 400 && text.ends_with("[line cut]"),
            "{}",
            text.len()
        );
    }

    #[test]
    fn dependency_and_vcs_dirs_are_skipped() {
        let base = Path::new("/repo");
        assert!(in_skipped_dir(
            Path::new("/repo/node_modules/x/a.js"),
            base,
            "**/*.js"
        ));
        assert!(in_skipped_dir(
            Path::new("/repo/sub/.git/HEAD"),
            base,
            "**/HEAD"
        ));
        assert!(!in_skipped_dir(
            Path::new("/repo/src/targets.rs"),
            base,
            "**/*.rs"
        ));
        // Named in the pattern: looked at on purpose.
        assert!(!in_skipped_dir(
            Path::new("/repo/node_modules/react/package.json"),
            base,
            "node_modules/react/package.json"
        ));
        // The base itself may be one of them (a project folder called `target`).
        assert!(!in_skipped_dir(
            Path::new("/w/target/src/a.rs"),
            Path::new("/w/target"),
            "**/*.rs"
        ));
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
        assert_eq!(cap_matches(&out, Some(&dir), 100, None), "src/a.rs:1:hit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_of_a_match_line() {
        assert_eq!(match_file("src/a.rs:12:let x = 1;"), "src/a.rs");
        assert_eq!(match_file("C:\\repo\\a.rs:3:fn main()"), "C:\\repo\\a.rs");
        assert_eq!(match_file("odd:name.txt:7:a:1:b"), "odd:name.txt");
        assert_eq!(match_file("no line number"), "no line number");
    }

    #[test]
    fn many_files_are_counted_quickly() {
        let mut out = String::new();
        for f in 0..20_000 {
            for l in 0..20 {
                out.push_str(&format!("/repo/pkg{}/file{f}.ts:{l}:e\n", f % 50));
            }
        }
        let t = std::time::Instant::now();
        let text = cap_matches(&out, Some(Path::new("/repo")), 100, None);
        assert!(
            text.contains("of 400000 matching lines shown, in 20000 files"),
            "{}",
            &text[text.len() - 300..]
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn grep_finds_matches_inside_a_skipped_dir_it_was_pointed_at() {
        let dir = std::env::temp_dir().join(format!("grep-own-{}", std::process::id()));
        let nm = dir.join("node_modules/dep");
        std::fs::create_dir_all(&nm).unwrap();
        std::fs::write(nm.join("x.js"), "needle\n").unwrap();
        let canon = dir.canonicalize().unwrap();
        let text = grep_search(
            "needle",
            "node_modules",
            &[canon.join("node_modules")],
            dir.to_str(),
            None,
        )
        .unwrap();
        assert_eq!(text, "node_modules/dep/x.js:1:needle");
        let none = grep_search(
            "needle",
            ".",
            std::slice::from_ref(&canon),
            dir.to_str(),
            None,
        )
        .unwrap();
        assert!(none.starts_with("No matches"), "{none}");
        let only_rs = grep_search(
            "needle",
            "node_modules",
            &[canon.join("node_modules")],
            dir.to_str(),
            Some("*.rs"),
        )
        .unwrap();
        assert!(only_rs.starts_with("No matches"), "{only_rs}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_trailing_double_star_lists_files_below_a_dir() {
        let dir = std::env::temp_dir().join(format!("glob-star-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools/bench/sub")).unwrap();
        std::fs::write(dir.join("tools/bench/a.txt"), "a").unwrap();
        std::fs::write(dir.join("tools/bench/sub/b.txt"), "b").unwrap();
        let w = dir.to_str();
        let sorted = |t: &str| {
            let mut v: Vec<String> = serde_json::from_str(t).unwrap();
            v.sort();
            v
        };
        let expected = vec!["tools/bench/a.txt", "tools/bench/sub/b.txt"];
        for pattern in ["tools/bench/**", "tools/bench/**/"] {
            let text = glob_files(pattern, &dir, w).unwrap();
            assert_eq!(sorted(&text), expected, "{pattern}: {text}");
        }
        // A directory name matches no files: empty list plus the hint.
        let text = glob_files("tools/bench", &dir, w).unwrap();
        assert_eq!(
            text,
            "[]\n(no files; a pattern ending in a directory matches nothing, use dir/**/* or dir/*.ext)"
        );
        // A missing file is just an empty list: nothing about directories.
        assert_eq!(glob_files("tools/missing.txt", &dir, w).unwrap(), "[]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn posix_classes_translate_outside_brackets_only() {
        assert_eq!(posix_classes(r"\d+\s\w"), "[0-9]+[[:space:]][[:alnum:]_]");
        assert_eq!(posix_classes(r"[\d]x\(y\)"), r"[\d]x\(y\)");
        assert_eq!(posix_classes(r"[]\d]\D"), r"[]\d][^0-9]");
        assert_eq!(posix_classes("a\\"), "a\\");
    }

    #[test]
    fn grep_reads_alternation_and_falls_back_to_plain_text() {
        let dir = std::env::temp_dir().join(format!("grep-ere-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.py"),
            "def write(self, s):\n    raise TypeError\nn = 42\n",
        )
        .unwrap();
        let w = dir.to_str();
        let canon = dir.canonicalize().unwrap();
        // Basic regex read `|` as text: this used to find nothing.
        let alt = grep_search(
            r"TypeError|write\(",
            ".",
            std::slice::from_ref(&canon),
            w,
            None,
        )
        .unwrap();
        assert_eq!(alt.lines().count(), 2, "{alt}");
        assert!(!alt.contains(PLAIN_NOTE), "{alt}");
        let digits = grep_search(r"n = \d+", ".", std::slice::from_ref(&canon), w, None).unwrap();
        assert!(digits.ends_with("a.py:3:n = 42"), "{digits}");
        // Not a valid regex: searched as written, and said so.
        let plain = grep_search("write(", ".", std::slice::from_ref(&canon), w, None).unwrap();
        assert!(plain.starts_with("a.py:1:def write("), "{plain}");
        assert!(plain.ends_with(PLAIN_NOTE), "{plain}");
        // Several folders: one list, and one "no matches" for all of them.
        std::fs::create_dir_all(dir.join("t")).unwrap();
        std::fs::write(dir.join("t/b.py"), "nothing here\n").unwrap();
        let two = [canon.clone(), canon.join("t")];
        let both = grep_search("TypeError", ". t", &two, w, None).unwrap();
        assert_eq!(both, "a.py:2:    raise TypeError", "{both}");
        let none = grep_search("absent_word", ". t", &two, w, None).unwrap();
        assert_eq!(none.matches("No matches").count(), 1, "{none}");
        // A missing path is still an error.
        assert!(grep_search("x", "nope", &[canon.join("nope")], w, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hunt3_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn a_file_at_the_per_file_cap_is_named() {
        let out: String = (0..50).map(|i| format!("/repo/big.rs:{i}:hit\n")).collect();
        let text = cap_matches(&out, Some(Path::new("/repo")), 100, Some(50));
        assert!(text.contains("these may have more: big.rs"), "{text}");
        let small = "/repo/a.rs:1:hit\n";
        assert!(!cap_matches(small, Some(Path::new("/repo")), 100, Some(50)).contains("have more"));
    }

    #[test]
    fn folder_globs_are_anchored_anywhere() {
        for (given, sent) in [
            ("*.ts", "*.ts"),
            ("src/**/*.ts", "**/src/**/*.ts"),
            ("!src/**", "!**/src/**"),
            ("./src/*.ts", "**/src/*.ts"),
            ("**/a/*.ts", "**/a/*.ts"),
            ("!/a/*.ts", "!/a/*.ts"),
        ] {
            assert_eq!(anchored_glob(given), sent);
        }
    }

    #[test]
    fn braces_are_expanded() {
        let all = |p: &str| expand_braces(p).unwrap();
        assert_eq!(all("**/*.{ts,tsx}"), ["**/*.ts", "**/*.tsx"]);
        assert_eq!(
            all("{a,b}/{c,d{e,f}}"),
            ["a/c", "a/de", "a/df", "b/c", "b/de", "b/df"]
        );
        assert_eq!(all("{x{a,b}}"), ["{xa}", "{xb}"]);
        for literal in ["{a}", "{}", "a{b,c", "[{]a,b}"] {
            assert_eq!(all(literal), [literal]);
        }
        assert!(expand_braces(&"{a,b}".repeat(20)).is_err());
    }

    #[test]
    fn glob_reads_braces_and_counts_each_file_once() {
        let d = std::env::temp_dir().join(format!("pipi-glob-brace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("src")).unwrap();
        for f in ["src/a.ts", "src/b.tsx", "src/c.js"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        let out = glob_files("**/*.{ts,tsx}", &d, d.to_str()).unwrap();
        assert_eq!(out, r#"["src/a.ts","src/b.tsx"]"#);
        let twice = glob_files("{src/*.ts,**/a.*}", &d, d.to_str()).unwrap();
        assert_eq!(twice, r#"["src/a.ts"]"#);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn grep_filters_hidden_files_braces_and_git() {
        let d = std::env::temp_dir().join(format!("pipi-grep-hidden-{}", uuid::Uuid::new_v4()));
        for f in [
            ".github/ci.yml",
            ".git/config",
            "wt/.git",
            "src/a.ts",
            "src/b.tsx",
            "c.md",
        ] {
            let p = d.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "needle\n").unwrap();
        }
        let canon = d.canonicalize().unwrap();
        let search = |glob: Option<&str>| {
            grep_search(
                "needle",
                ".",
                std::slice::from_ref(&canon),
                d.to_str(),
                glob,
            )
            .unwrap()
        };
        let all = search(None);
        assert_eq!(all.lines().count(), 4, "{all}");
        assert!(all.contains(".github/ci.yml:1:"), "{all}");
        assert!(
            !all.contains(".git/config") && !all.contains("wt/.git"),
            "{all}"
        );
        for glob in ["*.{ts,tsx}", "{src/*.ts,src/*.tsx}", "src/*.{ts,tsx}"] {
            let ts = search(Some(glob));
            assert_eq!(ts.lines().count(), 2, "{glob}: {ts}");
        }
        let not_md = search(Some("!*.md"));
        assert_eq!(not_md.lines().count(), 3, "{not_md}");
        assert!(!not_md.contains(".git/config"), "{not_md}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn grep_with_an_unreadable_folder_still_answers() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("pipi-grep-locked-{}", uuid::Uuid::new_v4()));
        let locked = d.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(d.join("a.txt"), "needle(\n").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        if std::fs::read_dir(&locked).is_err() {
            let canon = d.canonicalize().unwrap();
            let search = |pattern: &str| {
                grep_search(pattern, ".", std::slice::from_ref(&canon), d.to_str(), None).unwrap()
            };
            let none = search("absent");
            assert!(
                none.starts_with("No matches") && none.contains("could not be read"),
                "{none}"
            );
            let hit = search("needle(");
            assert!(
                hit.starts_with("a.txt:1:needle(") && hit.contains("locked"),
                "{hit}"
            );
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_with_brackets_is_globbed_literally() {
        let d = std::env::temp_dir().join(format!("pipi-glob-{}", uuid::Uuid::new_v4()));
        let dir = d.join("app").join("[slug]");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("page.tsx"), "x").unwrap();
        let out = glob_files("*.tsx", &dir, d.to_str()).unwrap();
        assert!(out.contains("page.tsx"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// The note that the search ran through grep, once per working folder in this process: it explains
/// the first result (no .gitignore), repeating it in every search only filled the context.
fn grep_note_once(work_dir: Option<&str>) -> Option<&'static str> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let key = work_dir.unwrap_or("").to_string();
    let first = SEEN
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut s| s.insert(key))
        .unwrap_or(true);
    first.then_some(GREP_NOTE)
}

const GREP_NOTE: &str = "(ripgrep is not installed: searched with grep, .gitignore not applied)";

#[cfg(test)]
mod grep_note_tests {
    use super::*;

    #[test]
    fn the_grep_note_is_given_once_per_folder() {
        let a = "/tmp/grep-note-test-a";
        let b = "/tmp/grep-note-test-b";
        assert_eq!(grep_note_once(Some(a)), Some(GREP_NOTE));
        assert_eq!(grep_note_once(Some(a)), None);
        assert_eq!(grep_note_once(Some(b)), Some(GREP_NOTE));
    }
}

/// A search path that does not exist, said plainly, with what its folder has under a similar name.
/// The raw ripgrep/grep error starts with the full absolute path, so a short preview of it was cut
/// before "No such file or directory" (BL-041).
fn missing_path(path: &str, resolved: &std::path::Path) -> anyhow::Error {
    let mut msg = format!("No such file or folder: {path}");
    let shown_parent = std::path::Path::new(path.trim()).parent();
    match resolved.parent() {
        Some(dir) if dir.is_dir() => {
            let stem = resolved
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut near: Vec<String> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let own = std::path::Path::new(&name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    (stem.len() >= 2 && (own == stem || own.starts_with(&stem))).then(|| {
                        let shown = match shown_parent {
                            Some(p) if !p.as_os_str().is_empty() => {
                                p.join(&name).display().to_string()
                            }
                            _ => name,
                        };
                        if e.path().is_dir() {
                            format!("{shown}/")
                        } else {
                            shown
                        }
                    })
                })
                .collect();
            near.sort();
            near.truncate(5);
            if !near.is_empty() {
                msg.push_str(&format!(". Similar names there: {}", near.join(", ")));
            }
        }
        _ => msg.push_str(
            ". Its folder does not exist either; glob_search or list_files finds the right path",
        ),
    }
    anyhow::anyhow!(msg)
}

#[cfg(test)]
mod missing_path_tests {
    use super::missing_path;

    #[test]
    fn a_missing_path_is_named_with_similar_names() {
        let d = std::env::temp_dir().join(format!("pipi-missing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("src/utils")).unwrap();
        std::fs::write(d.join("src/utils_test.rs"), "").unwrap();
        std::fs::write(d.join("src/other.rs"), "").unwrap();
        let e = missing_path("src/utils.rs", &d.join("src/utils.rs")).to_string();
        assert_eq!(
            e,
            "No such file or folder: src/utils.rs. Similar names there: src/utils/, src/utils_test.rs"
        );
        let e = missing_path("nope/x.rs", &d.join("nope/x.rs")).to_string();
        assert!(
            e.starts_with("No such file or folder: nope/x.rs. Its folder does not exist"),
            "{e}"
        );
        let e = missing_path("src/zzz", &d.join("src/zzz")).to_string();
        assert_eq!(e, "No such file or folder: src/zzz");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod search_control_tests {
    use super::*;

    #[test]
    fn glob_search_stays_within_work_dir() {
        let base = std::env::temp_dir().join(format!("pipi-glob-scope-{}", uuid::Uuid::new_v4()));
        let work = base.join("work");
        let sub = work.join("sub");
        let sibling = base.join("work2");
        let outside = base.join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(work.join("in.txt"), "inside").unwrap();
        std::fs::write(base.join("parent.txt"), "parent").unwrap();
        std::fs::write(sibling.join("sib.txt"), "sibling").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), work.join("link.txt")).unwrap();
            std::os::unix::fs::symlink(&outside, work.join("link_dir")).unwrap();
        }

        let w = work.to_str();
        assert!(glob_files("../*", &work, w).unwrap().starts_with("[]"));
        assert!(glob_files("../work2/*", &work, w)
            .unwrap()
            .starts_with("[]"));

        let stayed_inside = glob_files("../*.txt", &sub, w).unwrap();
        assert!(stayed_inside.contains("in.txt"), "{stayed_inside}");
        assert!(!stayed_inside.contains("parent.txt"), "{stayed_inside}");

        let all = glob_files("**/*", &work, w).unwrap();
        assert!(all.contains("in.txt"), "{all}");
        assert!(!all.contains("link.txt"), "{all}");
        assert!(!all.contains("link_dir"), "{all}");
        assert!(!all.contains("secret.txt"), "{all}");

        // Without a bound work directory, `..` keeps working as before.
        let unbound = glob_files("../*", &work, None).unwrap();
        assert!(unbound.contains("parent.txt"), "{unbound}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn run_search_command_enforces_timeout_and_preserves_partial_output() {
        let id = format!("search-timeout-{}", uuid::Uuid::new_v4());
        let args = vec!["-c".to_string(), "echo partial; sleep 30".to_string()];
        let started = std::time::Instant::now();
        let outcome = run_search_command("sh", &args, Some(&id), 1)
            .ok()
            .expect("spawn sh");
        match outcome {
            SearchOutcome::TimedOut(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(stdout.contains("partial"), "{stdout}");
                let text = format_timed_out_search(&stdout, None, 1, None);
                assert!(
                    text.contains("partial") && text.contains("timed out after 1s"),
                    "{text}"
                );
            }
            _ => panic!("expected timeout"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "took {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_search_command_stops_on_cancel() {
        let id = format!("search-cancel-{}", uuid::Uuid::new_v4());
        let id_for_thread = id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let _ = crate::tools::process_manager::cancel_execution(&id_for_thread);
        });
        let args = vec!["-c".to_string(), "sleep 30".to_string()];
        let started = std::time::Instant::now();
        let outcome = run_search_command("sh", &args, Some(&id), 10)
            .ok()
            .expect("spawn sh");
        assert!(matches!(outcome, SearchOutcome::Cancelled));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn grep_search_managed_skips_spawn_when_pre_cancelled() {
        let dir = std::env::temp_dir().join(format!("pipi-grep-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "needle\n").unwrap();
        let id = format!("grep-precancel-{}", uuid::Uuid::new_v4());
        let _ = crate::tools::process_manager::cancel_execution(&id);
        let out = grep_search_managed(
            "needle",
            ".",
            std::slice::from_ref(&dir),
            dir.to_str(),
            None,
            Some(&id),
            10,
        )
        .unwrap();
        assert_eq!(out.status, ToolTerminalStatus::Cancelled);
        assert_eq!(out.content, "cancelled");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
