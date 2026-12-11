//! Path-sandboxed file helpers used by the file tools (no Tauri dependency).
use crate::models::FileResponse;
use crate::path_security::is_within_dir;
use crate::utils::{AppError, AppResult};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct LocalFileToolError {
    pub error: bool,
    pub error_kind: String,
    pub message: String,
    pub path: String,
    pub cause: String,
}

/// Expand a leading `~` to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    let path = crate::tools::shell_profile::normalize_windows_native_path(path);
    if path.starts_with('~') {
        if let Some(home) = dirs::home_dir() {
            return PathBuf::from(path.replacen('~', &home.to_string_lossy(), 1));
        }
    }
    PathBuf::from(path)
}

pub fn resolve_existing_ancestor(path: &Path) -> AppResult<(PathBuf, PathBuf)> {
    let mut ancestor = path;
    let mut suffix: Vec<PathBuf> = Vec::new();

    while !ancestor.exists() {
        let name = ancestor.file_name().ok_or_else(|| {
            AppError::FileError(format!(
                "Cannot resolve path '{}': no existing parent",
                path.display()
            ))
        })?;
        suffix.push(PathBuf::from(name));
        ancestor = ancestor.parent().ok_or_else(|| {
            AppError::FileError(format!(
                "Cannot resolve path '{}': no existing parent",
                path.display()
            ))
        })?;
    }

    let mut canonical = ancestor.canonicalize().map_err(|e| {
        AppError::FileError(format!("Cannot resolve path '{}': {}", path.display(), e))
    })?;

    for part in suffix.iter().rev() {
        canonical.push(part);
    }

    Ok((canonical, ancestor.to_path_buf()))
}

pub fn validate_in_scope(
    canonical: &Path,
    scope_root: Option<&Path>,
    original_path: &str,
) -> AppResult<()> {
    if let Some(root) = scope_root {
        // AUDIT-FIX [fix-1#1-fa] — `is_within_dir` enforces a strict boundary
        // so a sibling like `workdir-evil` cannot pass the workdir check.
        if !is_within_dir(canonical, root) {
            return Err(AppError::FileError(format!(
                "Access denied: path '{}' is outside the bound work directory '{}'",
                original_path,
                root.display()
            )));
        }
        return Ok(());
    }

    Ok(())
}

pub fn classify_file_tool_error_kind(cause: &str) -> &'static str {
    let normalized = cause.to_lowercase();
    if normalized.contains("permission denied")
        || normalized.contains("access denied")
        || normalized.contains("outside the bound work directory")
    {
        return "access_denied";
    }
    if normalized.contains("not found") || normalized.contains("no such file") {
        return "not_found";
    }
    if normalized.contains("invalid") || normalized.contains("missing") {
        return "argument_invalid";
    }
    "io_error"
}

pub fn build_local_file_tool_error(
    path: &str,
    operation: &str,
    cause: impl Into<String>,
) -> LocalFileToolError {
    let cause = cause.into();
    LocalFileToolError {
        error: true,
        error_kind: classify_file_tool_error_kind(&cause).to_string(),
        message: format!("Failed to {} '{}': {}", operation, path, cause),
        path: path.to_string(),
        cause,
    }
}

pub fn resolve_path(path: &str, work_dir: Option<&str>) -> AppResult<PathBuf> {
    let scope_root = match work_dir {
        Some(dir) => {
            // Canonicalize work_dir first for atomic validation
            let expanded = expand_home(dir);
            Some(expanded.canonicalize().map_err(|e| {
                AppError::FileError(format!("Cannot resolve work directory '{}': {}", dir, e))
            })?)
        }
        None => None,
    };

    let expanded = expand_home(path);
    let candidate = if expanded.is_absolute() {
        expanded
    } else if let Some(root) = scope_root.as_ref() {
        root.join(expanded)
    } else {
        expanded
    };

    let canonical = if candidate.exists() {
        candidate
            .canonicalize()
            .map_err(|e| AppError::FileError(format!("Cannot resolve path '{}': {}", path, e)))?
    } else if fs::symlink_metadata(&candidate).is_ok_and(|m| m.file_type().is_symlink()) {
        // A link whose target does not exist yet: a write follows the link (and any link that
        // target is), so what is checked is where the last one points, hop by hop.
        let mut at = candidate.clone();
        for hop in 0.. {
            if hop > 40 {
                return Err(AppError::FileError(format!(
                    "Cannot resolve path '{}': too many levels of symbolic links",
                    path
                )));
            }
            if !fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
                break;
            }
            let link = fs::read_link(&at).map_err(|e| {
                AppError::FileError(format!("Cannot resolve path '{}': {}", path, e))
            })?;
            // Relative to the link's real parent folder.
            let parent = at.parent().unwrap_or(Path::new("/"));
            let parent = resolve_existing_ancestor(parent)?.0;
            let target = if link.is_absolute() {
                link
            } else {
                parent.join(link)
            };
            let mut lexical = PathBuf::new();
            for c in target.components() {
                match c {
                    std::path::Component::ParentDir => {
                        lexical.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => lexical.push(other.as_os_str()),
                }
            }
            at = lexical;
        }
        resolve_existing_ancestor(&at)?.0
    } else {
        resolve_existing_ancestor(&candidate)?.0
    };

    // Validate canonical path against scope_root (atomic operation)
    validate_in_scope(&canonical, scope_root.as_deref(), path)?;
    Ok(canonical)
}

pub fn read_file_for_tool(
    path: &str,
    work_dir: Option<&str>,
) -> Result<FileResponse, LocalFileToolError> {
    let expanded_path = resolve_path(path, work_dir)
        .map_err(|e| build_local_file_tool_error(path, "read file", e.to_string()))?;
    let content = fs::read_to_string(&expanded_path)
        .map_err(|e| build_local_file_tool_error(path, "read file", e.to_string()))?;

    Ok(FileResponse {
        content,
        path: expanded_path.to_string_lossy().to_string(),
    })
}

/// Largest slice of a file `read_file` returns in one call (characters). Reading a whole 4,000-line
/// module put ~62,000 tokens in the context for a two-line fix; the model asks for ranges instead.
/// `PIPISHRIMP_READ_CAP_CHARS` overrides it; 0 means no cap.
pub const READ_CAP_CHARS: usize = 30_000;
pub const READ_CAP_ENV: &str = "PIPISHRIMP_READ_CAP_CHARS";

fn read_cap_chars() -> usize {
    std::env::var(READ_CAP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(READ_CAP_CHARS)
}

/// The part of `content` starting at 1-based line `offset`, at most `limit` lines and `cap` characters
/// (`cap` 0 = unlimited). A file that fits is returned unchanged; otherwise the slice ends with a line
/// saying which lines were shown and how to read on.
pub fn slice_for_read(
    content: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    cap: usize,
) -> String {
    let total = content.lines().count();
    let start = offset.unwrap_or(1).max(1);
    if offset.is_none() && limit.is_none() && (cap == 0 || content.chars().count() <= cap) {
        return content.to_string();
    }
    let max_lines = limit.unwrap_or(usize::MAX);
    let mut out = String::new();
    let (mut shown, mut last) = (0usize, start.saturating_sub(1));
    // A line longer than the cap is shown cut: say so, or it reads as the whole line.
    let mut cut: Option<(usize, usize)> = None;
    for line in content.split_inclusive('\n').skip(start - 1) {
        // The text of the line, not its terminator (a full line is not a cut one).
        let width = line.trim_end_matches(['\n', '\r']).chars().count();
        if shown >= max_lines || (cap != 0 && shown > 0 && out.chars().count() + width > cap) {
            break;
        }
        if cap != 0 && shown == 0 && width > cap {
            out.extend(line.chars().take(cap)); // a single huge line: show its start
            cut = Some((start, width));
        } else {
            out.push_str(line);
        }
        shown += 1;
        last = start - 1 + shown;
    }
    if shown == 0 {
        return format!("[file has {total} lines; offset {start} is past the end]");
    }
    if let Some((line_no, width)) = cut {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "[line {line_no} has {width} characters; only the first {cap} are shown. The file cannot be read whole: change it with edit_file, not by writing back what is shown]\n"
        ));
    }
    if last < total || start > 1 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("[showing lines {start}-{last} of {total}"));
        if last < total {
            out.push_str(&format!(
                "; call read_file again with offset={} to continue",
                last + 1
            ));
        }
        out.push(']');
    }
    out
}

pub fn read_file_range_for_tool(
    path: &str,
    work_dir: Option<&str>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<FileResponse, LocalFileToolError> {
    let mut response = read_file_for_tool(path, work_dir)?;
    response.content = slice_for_read(&response.content, offset, limit, read_cap_chars());
    Ok(response)
}

/// A placeholder line a model writes instead of code it means to keep (`// ... existing code
/// ...`, `# rest of the file unchanged`). Write and edit tools put text in literally, so such a
/// line would delete the code it stands for.
pub fn elision_marker(text: &str) -> Option<&str> {
    const WORDS: [&str; 9] = [
        "existing",
        "rest of",
        "unchanged",
        "remaining",
        "same as before",
        "omitted",
        "previous code",
        "other code",
        "as before",
    ];
    // The comment part of a line: a whole-line comment, or a trailing `//` / `/*` / `#` one.
    fn comment_of(t: &str) -> Option<&str> {
        for opener in ["{/*", "//", "/*", "<!--", "#", "--", "*"] {
            if let Some(rest) = t.strip_prefix(opener) {
                return Some(rest);
            }
        }
        [" // ", " /* ", " # "]
            .iter()
            .find_map(|o| t.find(o).map(|i| &t[i + o.len()..]))
    }
    text.lines().find(|l| {
        let Some(body) = comment_of(l.trim()) else {
            return false;
        };
        // The ellipsis must be the comment's own content (`// ... existing code ...`), not
        // a word in a real comment (`// see the docs... existing users are migrated`).
        let body = body
            .trim()
            .trim_end_matches("*/}")
            .trim_end_matches("*/")
            .trim_end_matches("-->")
            .trim();
        let body = body
            .trim_start_matches(|c: char| matches!(c, '/' | '*' | '!' | '[' | '(' | ' '))
            .trim_end_matches(|c: char| matches!(c, ']' | ')' | ' '));
        let lower = body.to_ascii_lowercase();
        // `... existing code` or `existing code ...`: the ellipsis frames the comment.
        (lower.starts_with("...")
            || lower.starts_with('…')
            || lower.ends_with("...")
            || lower.ends_with('…'))
            && WORDS.iter().any(|w| lower.contains(w))
    })
}

/// The error for new content that elides code with a placeholder the old content did not have.
pub fn elision_error(new_text: &str, old_text: &str) -> Option<String> {
    let line = elision_marker(new_text)?;
    if old_text.contains(line.trim()) {
        return None;
    }
    Some(format!(
        "the new text contains the placeholder `{}`; the text is written literally, so the code it stands for would be deleted. Write the full text (or edit a smaller part with edit_file).",
        line.trim()
    ))
}

pub fn write_file_for_tool(
    path: &str,
    content: &str,
    work_dir: Option<&str>,
) -> Result<String, LocalFileToolError> {
    let expanded_path = resolve_path(path, work_dir)
        .map_err(|e| build_local_file_tool_error(path, "write file", e.to_string()))?;
    // Overwriting a file with "// ... existing code ..." would delete that code.
    if let Ok(old) = fs::read_to_string(&expanded_path) {
        if let Some(e) = elision_error(content, &old) {
            return Err(build_local_file_tool_error(path, "write file", e));
        }
    }

    if let Some(parent) = expanded_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                build_local_file_tool_error(path, "create parent directory", e.to_string())
            })?;
        }
    }

    fs::write(&expanded_path, content)
        .map_err(|e| build_local_file_tool_error(path, "write file", e.to_string()))?;

    Ok(format!(
        "Successfully wrote {} bytes to {}",
        content.len(),
        expanded_path.display()
    ))
}

pub fn create_directory_for_tool(
    path: &str,
    work_dir: Option<&str>,
) -> Result<String, LocalFileToolError> {
    let expanded_path = resolve_path(path, work_dir)
        .map_err(|e| build_local_file_tool_error(path, "create directory", e.to_string()))?;
    fs::create_dir_all(&expanded_path)
        .map_err(|e| build_local_file_tool_error(path, "create directory", e.to_string()))?;

    Ok(format!(
        "Directory created successfully: {}",
        expanded_path.display()
    ))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod elision_tests {
    use super::*;

    #[test]
    fn placeholders_for_kept_code_are_caught() {
        for t in [
            "fn a() {}\n// ... existing code ...\nfn b() {}",
            "    # ... rest of the file unchanged",
            "/* ... remaining methods omitted ... */",
            "<!-- … same as before … -->",
        ] {
            assert!(elision_marker(t).is_some(), "{t}");
        }
        for t in [
            "      {/* ... existing JSX ... */}",
            "  foo(); // ... rest unchanged",
            "// rest of the file unchanged ...",
            "/* [... existing methods ...] */",
        ] {
            assert!(elision_marker(t).is_some(), "{t}");
        }
        for t in [
            "x = ...  # Ellipsis is fine",
            "def stub(): ...",
            "// existing users are migrated below",
            "print('...')",
            "// Note: the cache keeps existing entries... see below",
            "/// The rest of the file is unchanged... by design",
        ] {
            assert!(elision_marker(t).is_none(), "{t}");
        }
        // A marker the file already had is not new.
        let old = "a\n// ... existing code ...\nb";
        assert!(elision_error(old, old).is_none());
        assert!(elision_error("// ... existing code ...", "a").is_some());
    }
}
