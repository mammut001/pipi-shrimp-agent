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

/// Expand a leading `~` (alone, or before `/` or `\`) to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    let path = crate::tools::shell_profile::normalize_windows_native_path(path);
    if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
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
                "Access denied: path '{}' is outside the bound work directory '{}'. Use a path inside it (scratch files too); to use files elsewhere, start the session in a folder that contains both (pipishrimp -C <dir>).",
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
                        // `..` is the parent of where the path so far really is, as the kernel
                        // resolves it: `sub/..` is not `.` when `sub` is a link.
                        if let Ok(real) = lexical.canonicalize() {
                            lexical = real;
                        }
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
    let content = fs::read_to_string(&expanded_path).map_err(|e| {
        let cause = match (e.kind() == std::io::ErrorKind::InvalidData)
            .then(|| fs::read(&expanded_path).ok())
            .flatten()
        {
            Some(bytes) => describe_non_text(&bytes).unwrap_or_else(|| e.to_string()),
            None => e.to_string(),
        };
        build_local_file_tool_error(path, "read file", cause)
    })?;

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
            .trim_start_matches(['/', '*', '!', '[', '(', ' '])
            .trim_end_matches([']', ')', ' ']);
        let lower = body.to_ascii_lowercase();
        // `... existing code`: the ellipsis frames the comment.
        if lower.starts_with("...") || lower.starts_with('…') {
            return WORDS.iter().any(|w| lower.contains(w));
        }
        // `existing code ...`: ordinary comments end so too (`# Stop existing
        // containers...`), so this one has to open like a placeholder.
        (lower.ends_with("...") || lower.ends_with('…'))
            && opens_like_a_placeholder(lower.trim_end_matches(['.', '…', ' ']))
    })
}

/// `rest of ...`, `existing methods`, `the remaining code`, `unchanged` and the like.
fn opens_like_a_placeholder(body: &str) -> bool {
    const PHRASES: [&str; 6] = [
        "rest of",
        "unchanged",
        "same as before",
        "previous code",
        "other code",
        "omitted",
    ];
    const KEPT: [&str; 22] = [
        "code",
        "method",
        "function",
        "import",
        "content",
        "jsx",
        "field",
        "propert",
        "case",
        "test",
        "route",
        "handler",
        "logic",
        "implementation",
        "definition",
        "type",
        "style",
        "component",
        "export",
        "variable",
        "setting",
        "config",
    ];
    let body = body
        .strip_prefix("the ")
        .or_else(|| body.strip_prefix("keep "))
        .unwrap_or(body);
    if PHRASES.iter().any(|p| body.starts_with(p)) {
        return true;
    }
    let Some(what) = body
        .strip_prefix("existing ")
        .or_else(|| body.strip_prefix("remaining "))
    else {
        return false;
    };
    let word = what
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default();
    KEPT.iter().any(|kept| {
        word.strip_prefix(kept)
            .is_some_and(|end| matches!(end, "" | "s" | "y" | "ies"))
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

/// Why `bytes` cannot be handled as text, worded for the model (with the way out); `None` when
/// they are valid UTF-8.
pub(crate) fn describe_non_text(bytes: &[u8]) -> Option<String> {
    let err = std::str::from_utf8(bytes).err()?;
    let magic: &[(&[u8], &str)] = &[
        (b"\x89PNG", "PNG image"),
        (b"\xFF\xD8\xFF", "JPEG image"),
        (b"GIF8", "GIF image"),
        (b"%PDF", "PDF"),
        (b"PK\x03\x04", "zip archive"),
        (b"\x1F\x8B", "gzip data"),
        (b"\x7FELF", "ELF executable"),
    ];
    let kind = magic
        .iter()
        .find(|(m, _)| bytes.starts_with(m))
        .map(|k| k.1);
    if let Some(kind) = kind {
        return Some(format!(
            "binary file ({kind}, {} bytes); not readable or editable as text",
            bytes.len()
        ));
    }
    if bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
        return Some("not UTF-8: the file is UTF-16 text (it starts with a byte order mark). View or convert it with a command such as `iconv -f UTF-16 -t UTF-8 <file>`".to_string());
    }
    if bytes.contains(&0) {
        return Some(format!(
            "binary file ({} bytes, contains NUL bytes); not readable or editable as text",
            bytes.len()
        ));
    }
    let at = err.valid_up_to();
    let line = bytes[..at].iter().filter(|b| **b == b'\n').count() + 1;
    Some(format!(
        "not UTF-8 text (first invalid byte 0x{:02X} at offset {at}, line {line}; possibly Latin-1). View it with a command such as `iconv -f latin1 -t utf-8 <file>`; change it with a byte-safe command such as `LC_ALL=C sed -i`, keeping its encoding",
        bytes[at]
    ))
}

#[cfg(test)]
mod text_form_tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("pipi-textform-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&p).unwrap();
            Dir(fs::canonicalize(p).unwrap())
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn non_text_files_are_described() {
        assert_eq!(describe_non_text(b"fine"), None);
        assert!(describe_non_text(b"\x89PNG\r\n\x1a\n\0\0")
            .unwrap()
            .starts_with("binary file (PNG image, 10 bytes)"));
        assert!(describe_non_text(b"a\nname=Caf\xe9\n")
            .unwrap()
            .starts_with("not UTF-8 text (first invalid byte 0xE9 at offset 10, line 2"));
        assert!(describe_non_text(b"\0\xff")
            .unwrap()
            .contains("contains NUL bytes"));
    }

    #[test]
    fn read_file_explains_a_latin1_file() {
        let dir = Dir::new();
        fs::write(dir.path().join("s.ini"), b"name=Caf\xe9\n").unwrap();
        let err = read_file_for_tool("s.ini", dir.path().to_str())
            .err()
            .unwrap();
        assert!(
            err.message.contains("first invalid byte 0xE9"),
            "{}",
            err.message
        );
        assert!(err.message.contains("sed -i"), "{}", err.message);
    }

    #[test]
    fn write_file_keeps_a_bom_and_reports_a_change_of_encoding() {
        let dir = Dir::new();
        let wd = dir.path().to_str();
        let f = dir.path().join("a.ps1");
        fs::write(&f, b"\xEF\xBB\xBFa\r\nb\r\n").unwrap();
        let out = write_file_for_tool("a.ps1", "é\nc\n", wd).unwrap();
        assert!(out.contains("byte order mark"), "{out}");
        assert_eq!(fs::read(&f).unwrap(), "\u{feff}é\r\nc\r\n".as_bytes());
        // not doubled
        write_file_for_tool("a.ps1", "\u{feff}x", wd).unwrap();
        assert_eq!(fs::read(&f).unwrap(), "\u{feff}x".as_bytes());

        fs::write(&f, b"caf\xE9\r\n").unwrap();
        let out = write_file_for_tool("a.ps1", "café\n", wd).unwrap();
        assert!(out.contains("probably Latin-1"), "{out}");
        assert_eq!(fs::read(&f).unwrap(), "café\r\n".as_bytes());
        // ASCII is the same in both
        fs::write(&f, b"caf\xE9").unwrap();
        let out = write_file_for_tool("a.ps1", "cafe", wd).unwrap();
        assert!(!out.contains("Note:"), "{out}");

        fs::write(&f, b"\xFF\xFEa\x00").unwrap();
        let out = write_file_for_tool("a.ps1", "a", wd).unwrap();
        assert!(out.contains("was UTF-16"), "{out}");

        fs::write(&f, b"\x89PNG\r\n\x1a\n\x00").unwrap();
        let out = write_file_for_tool("a.ps1", "é\n", wd).unwrap();
        assert!(!out.contains("Note:"), "{out}");
    }

    #[test]
    fn write_file_keeps_crlf_of_a_pure_crlf_file() {
        let dir = Dir::new();
        let wd = dir.path().to_str();
        let f = dir.path().join("a.ini");
        fs::write(&f, "a\r\nb\r\n").unwrap();
        let out = write_file_for_tool("a.ini", "a\nc\n", wd).unwrap();
        assert!(out.contains("kept the file's CRLF"), "{out}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "a\r\nc\r\n");
        // Content that brings its own CRs is written as given.
        write_file_for_tool("a.ini", "a\r\nb\n", wd).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "a\r\nb\n");
        // A mixed file is not converted, nor is a new one.
        write_file_for_tool("a.ini", "x\ny\n", wd).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "x\ny\n");
        write_file_for_tool("new.ini", "x\ny\n", wd).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("new.ini")).unwrap(),
            "x\ny\n"
        );
    }
}

/// Write `content` to `path` atomically when safe to rename (regular, single-linked target).
/// Preserves symlinks (replacing the target), existing file permissions from creation time,
/// and falls back to writing in place for dangling symlinks, non-regular files, multi-linked
/// files, or when rename is denied on a writable target.
pub(crate) fn write_file_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    // Follow symlinks so the link stays intact and its target is replaced.
    // Dangling symlinks cannot be canonicalized, so write as today (no rename).
    let target = match fs::symlink_metadata(path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => match fs::canonicalize(path) {
            Ok(real) => real,
            Err(_) => return fs::write(path, content),
        },
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let path = target.as_path();

    let existing_meta = match fs::metadata(path) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };

    if let Some(meta) = &existing_meta {
        if !meta.is_file() {
            return fs::write(path, content);
        }
        // Keep shared hard links pointing to the same inode so other names see the update.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // A file of another user would become ours with a rename.
            // SAFETY: geteuid has no preconditions.
            if meta.nlink() > 1 || meta.uid() != unsafe { libc::geteuid() } {
                return fs::write(path, content);
            }
        }
        // A rename would replace a read-only file; writing to one has to fail.
        fs::OpenOptions::new().write(true).open(path)?;
    }

    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Short unique name avoids ENAMETOOLONG on long basenames and concurrent collisions.
    let tmp = dir.join(format!(".pipi-tmp-{}", uuid::Uuid::new_v4().simple()));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(meta) = &existing_meta {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Set mode at creation time so private content is never briefly world-readable.
        opts.mode(meta.permissions().mode() & 0o7777);
    }

    struct TempGuard<'a> {
        path: &'a Path,
        active: bool,
    }
    impl Drop for TempGuard<'_> {
        fn drop(&mut self) {
            if self.active {
                let _ = fs::remove_file(self.path);
            }
        }
    }

    // Declare guard before file so the handle closes before TempGuard removes tmp on error.
    let mut guard = TempGuard {
        path: &tmp,
        active: false,
    };
    let mut file = match opts.open(&tmp) {
        Ok(f) => f,
        Err(e) if existing_meta.is_some() && e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Directory may not be writable while the file is; fall back to in-place write.
            return fs::write(path, content);
        }
        Err(e) => return Err(e),
    };
    guard.active = true;

    #[cfg(unix)]
    if let Some(meta) = &existing_meta {
        use std::os::unix::fs::MetadataExt;
        // A new file has our own group (or the folder's): keep the target's, so a file shared
        // through its group stays readable. Before the mode, since chown can clear setuid bits.
        if file.metadata()?.gid() != meta.gid()
            && std::os::unix::fs::fchown(&file, None, Some(meta.gid())).is_err()
        {
            drop(file);
            drop(guard);
            return fs::write(path, content);
        }
        file.set_permissions(meta.permissions())?;
    }
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);

    #[cfg(not(unix))]
    if let Some(meta) = &existing_meta {
        fs::set_permissions(&tmp, meta.permissions())?;
    }

    match fs::rename(&tmp, path) {
        Ok(()) => {
            guard.active = false;
            Ok(())
        }
        Err(e) if existing_meta.is_some() && e.kind() == std::io::ErrorKind::PermissionDenied => {
            // Remove temp file before falling back (e.g. sticky directory).
            drop(guard);
            fs::write(path, content)
        }
        Err(e) => Err(e),
    }
}

pub fn write_file_for_tool(
    path: &str,
    content: &str,
    work_dir: Option<&str>,
) -> Result<String, LocalFileToolError> {
    let expanded_path = resolve_path(path, work_dir)
        .map_err(|e| build_local_file_tool_error(path, "write file", e.to_string()))?;
    let mut keep_crlf = false;
    let mut keep_bom = false;
    // Set when the old text was in another encoding: (its name, iconv's name for it).
    let mut recoded = None;
    if let Ok(bytes) = fs::read(&expanded_path) {
        let (old, had_bom, encoding) = decode_old_text(&bytes);
        if let Some(old) = old {
            // Overwriting a file with "// ... existing code ..." would delete that code.
            if let Some(e) = elision_error(content, &old) {
                return Err(build_local_file_tool_error(path, "write file", e));
            }
            // Models write LF; rewriting a CRLF file must not change its line endings.
            keep_crlf = old.contains("\r\n")
                && !old.replace("\r\n", "").contains('\n')
                && content.contains('\n')
                && !content.contains('\r');
        }
        // Models do not reproduce a byte order mark either.
        keep_bom = had_bom && !content.starts_with('\u{feff}');
        // ASCII is the same bytes in Latin-1.
        recoded = encoding.filter(|(_, iconv)| *iconv == "UTF-16" || !content.is_ascii());
    }
    let mut converted = std::borrow::Cow::Borrowed(content);
    if keep_crlf {
        converted = converted.replace('\n', "\r\n").into();
    }
    if keep_bom {
        converted.to_mut().insert(0, '\u{feff}');
    }
    let content: &str = &converted;

    if let Some(parent) = expanded_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                build_local_file_tool_error(path, "create parent directory", e.to_string())
            })?;
        }
    }

    write_file_atomic(&expanded_path, content.as_bytes())
        .map_err(|e| build_local_file_tool_error(path, "write file", e.to_string()))?;

    let mut message = format!(
        "Successfully wrote {} bytes to {}",
        content.len(),
        expanded_path.display()
    );
    if keep_crlf {
        message.push_str(" (kept the file's CRLF line endings)");
    }
    if keep_bom {
        message.push_str(" (kept the file's UTF-8 byte order mark)");
    }
    if let Some((name, iconv)) = recoded {
        message.push_str(&format!(
            "\nNote: the file was {name} and is now UTF-8. If its reader needs the old encoding, convert it back: `iconv -f UTF-8 -t {iconv} <file> > <tmp> && cat <tmp> > <file>`"
        ));
    }
    Ok(message)
}

/// A file about to be overwritten, as text: the text (`None` for a binary file), whether it
/// starts with a UTF-8 byte order mark, and its encoding when that is not UTF-8.
fn decode_old_text(bytes: &[u8]) -> (Option<String>, bool, Option<(&'static str, &'static str)>) {
    let had_bom = bytes.starts_with(b"\xEF\xBB\xBF");
    let body = if had_bom { &bytes[3..] } else { bytes };
    if let Ok(text) = std::str::from_utf8(body) {
        return (Some(text.to_string()), had_bom, None);
    }
    let big_endian = bytes.starts_with(b"\xFE\xFF");
    if big_endian || bytes.starts_with(b"\xFF\xFE") {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| {
                if big_endian {
                    u16::from_be_bytes([c[0], c[1]])
                } else {
                    u16::from_le_bytes([c[0], c[1]])
                }
            })
            .collect();
        let text = String::from_utf16_lossy(&units);
        return (Some(text), false, Some(("UTF-16", "UTF-16")));
    }
    if describe_non_text(bytes).is_some_and(|why| why.starts_with("binary")) {
        return (None, false, None);
    }
    let text = bytes.iter().map(|&b| char::from(b)).collect();
    (
        Some(text),
        false,
        Some(("not UTF-8 (probably Latin-1)", "ISO-8859-1")),
    )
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
            "// existing code ...",
            "# keep existing imports...",
            "// the remaining properties…",
        ] {
            assert!(elision_marker(t).is_some(), "{t}");
        }
        for t in [
            "x = ...  # Ellipsis is fine",
            "def stub(): ...",
            "// existing users are migrated below",
            "print('...')",
            "# Stop existing containers...",
            "// Fetch remaining pages...",
            "// Loading remaining items...",
            "# Remove existing build artifacts...",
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

#[cfg(all(test, unix))]
mod dangling_parent_tests {
    use super::resolve_path;
    use std::os::unix::fs::symlink;

    #[test]
    fn dot_dot_after_a_linked_folder_resolves_like_the_kernel() {
        let tmp = std::env::temp_dir().join(format!("pipi-dangling-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("deep/r")).unwrap();
        let root = tmp.canonicalize().unwrap();
        std::fs::write(root.join("t.txt"), "precious").unwrap();
        symlink(root.join("deep/r"), root.join("sub")).unwrap();
        symlink("sub/../t.txt", root.join("L")).unwrap();

        let got = resolve_path("L", Some(root.to_str().unwrap()));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(got.unwrap(), root.join("deep/t.txt"));
    }
}

/// `read_file` arguments as a model sometimes writes them: a range packed into `offset`
/// (`"560, 590"`, `"[560, 590]"`, `"1, limit 1"`), a number as a string, or the range under another
/// tool's names (`start`/`start_line`/`line`/`from`, `end`/`end_line`, `length`/`count`,
/// `view_range: [a, b]`). Read as the offset and limit they mean instead of failing schema
/// validation. A name is removed only when it was read (or offset/limit already said it); anything
/// else, and any negative value, is left for the validator, which names it.
pub fn coerce_read_range(args: &mut serde_json::Value) {
    use serde_json::Value;
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    // The numbers in a string; `None` for a negative value ("-1"), which is not a range.
    let numbers = |s: &str| -> Option<Vec<u64>> {
        if s.trim_start().starts_with('-') {
            return None;
        }
        Some(
            s.split(|c: char| !c.is_ascii_digit())
                .filter(|t| !t.is_empty())
                .filter_map(|t| t.parse().ok())
                .collect(),
        )
    };
    // A whole number written as a float (400.0) passes the schema's "integer".
    let whole = |v: &Value| -> Option<i64> {
        v.as_i64().or_else(|| {
            v.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < i64::MAX as f64)
                .map(|f| f as i64)
        })
    };
    let num = |v: &Value| -> Option<u64> {
        v.as_u64()
            .or_else(|| whole(v).and_then(|n| u64::try_from(n).ok()))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    };
    let set =
        |obj: &serde_json::Map<String, Value>, k: &str| obj.get(k).is_some_and(|v| !v.is_null());
    // Lines `first..=last` as a limit; `None` when last is before first.
    let span = |first: u64, last: u64| (last >= first).then(|| (last - first).saturating_add(1));

    for (k, v) in obj.iter_mut() {
        let numeric = matches!(
            k.as_str(),
            "offset"
                | "limit"
                | "start"
                | "start_line"
                | "line"
                | "from"
                | "end"
                | "end_line"
                | "length"
                | "count"
        );
        if numeric && v.is_f64() {
            if let Some(n) = num(v) {
                *v = n.into();
            }
        }
    }
    if let Some(Value::String(s)) = obj.get("limit").cloned() {
        if let Some([n]) = numbers(&s).as_deref() {
            obj.insert("limit".into(), (*n).into());
        }
    }
    if let Some(Value::String(s)) = obj.get("offset").cloned() {
        if let Some(nums) = numbers(&s) {
            if let Some(&first) = nums.first() {
                obj.insert("offset".into(), first.into());
                if let (Some(&second), false) = (nums.get(1), set(obj, "limit")) {
                    if s.to_ascii_lowercase().contains("limit") {
                        obj.insert("limit".into(), second.into());
                    } else if let Some(n) = span(first, second) {
                        // "560, 590": lines 560 to 590.
                        obj.insert("limit".into(), n.into());
                    }
                }
            }
        }
    }

    // A model that fills optional fields with 0 means "no limit".
    if obj.get("limit").and_then(Value::as_u64) == Some(0) {
        obj.remove("limit");
    }

    const START: &[&str] = &["start", "start_line", "line", "from"];
    const END: &[&str] = &["end", "end_line"];
    const LEN: &[&str] = &["length", "count"];
    let mut read: Vec<&str> = Vec::new();
    if let Some(Value::Array(r)) = obj.get("view_range").cloned() {
        // The text-editor tool's [first, last]; last -1 means to the end.
        if let (Some(a), Some(b)) = (r.first().and_then(num), r.get(1).and_then(whole)) {
            if !set(obj, "offset") {
                obj.insert("offset".into(), a.into());
            }
            if !set(obj, "limit") && b >= 0 {
                if let Some(n) = span(a.max(1), b as u64) {
                    obj.insert("limit".into(), n.into());
                }
            }
            read.push("view_range");
        }
    }
    for k in START {
        match obj.get(*k).and_then(num) {
            Some(v) if !set(obj, "offset") => {
                obj.insert("offset".into(), v.into());
                read.push(k);
            }
            Some(_) => read.push(k),
            None => {}
        }
    }
    let first = obj.get("offset").and_then(num).unwrap_or(1).max(1);
    for k in LEN {
        match obj.get(*k).and_then(num) {
            Some(n) if n > 0 && !set(obj, "limit") => {
                obj.insert("limit".into(), n.into());
                read.push(k);
            }
            Some(_) if set(obj, "limit") => read.push(k),
            _ => {}
        }
    }
    for k in END {
        match obj.get(*k).and_then(num) {
            Some(last) if !set(obj, "limit") => {
                if let Some(n) = span(first, last) {
                    obj.insert("limit".into(), n.into());
                    read.push(k);
                }
            }
            Some(_) => read.push(k),
            None => {}
        }
    }
    obj.retain(|k, _| !read.contains(&k.as_str()));
}

#[cfg(test)]
mod coerce_tests {
    use super::coerce_read_range;
    use serde_json::json;

    fn c(v: serde_json::Value) -> serde_json::Value {
        let mut v = v;
        coerce_read_range(&mut v);
        v
    }

    #[test]
    fn whole_floats_are_numbers_and_limit_zero_is_no_limit() {
        assert_eq!(
            c(json!({"path": "a", "offset": 400.0, "limit": 50.0})),
            json!({"path": "a", "offset": 400, "limit": 50})
        );
        assert_eq!(
            c(json!({"path": "a", "start_line": 400.0, "end_line": 449.0})),
            json!({"path": "a", "offset": 400, "limit": 50})
        );
        assert_eq!(
            c(json!({"path": "a", "view_range": [400.0, -1.0]})),
            json!({"path": "a", "offset": 400})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": 0, "limit": 0})),
            json!({"path": "a", "offset": 0})
        );
        assert_eq!(
            c(json!({"path": "a", "limit": "0", "length": 7})),
            json!({"path": "a", "limit": 7})
        );
        // Fractions and negatives are left for the validator.
        assert_eq!(
            c(json!({"path": "a", "offset": 1.5, "limit": -2.0})),
            json!({"path": "a", "offset": 1.5, "limit": -2.0})
        );
    }

    #[test]
    fn other_names_for_the_range() {
        let r = |v| c(v);
        assert_eq!(
            r(json!({"path": "a", "offset": 276, "length": 70})),
            json!({"path": "a", "offset": 276, "limit": 70})
        );
        assert_eq!(
            r(json!({"path": "a", "offset": 10, "end": 19})),
            json!({"path": "a", "offset": 10, "limit": 10})
        );
        // The start under another name is kept with its end (not read from line 1).
        assert_eq!(
            r(json!({"path": "a", "start": 100, "end": 150})),
            json!({"path": "a", "offset": 100, "limit": 51})
        );
        assert_eq!(
            r(json!({"path": "a", "start_line": 400, "end_line": 450})),
            json!({"path": "a", "offset": 400, "limit": 51})
        );
        assert_eq!(
            r(json!({"path": "a", "line": 400})),
            json!({"path": "a", "offset": 400})
        );
        assert_eq!(
            r(json!({"path": "a", "view_range": [400, 450]})),
            json!({"path": "a", "offset": 400, "limit": 51})
        );
        assert_eq!(
            r(json!({"path": "a", "view_range": [400, -1]})),
            json!({"path": "a", "offset": 400})
        );
        // A valid limit wins over the junk next to it (both seen in bench runs).
        assert_eq!(
            r(json!({"path": "a", "offset": 276, "length": 70, "limit": 60})),
            json!({"path": "a", "offset": 276, "limit": 60})
        );
        assert_eq!(
            r(json!({"path": "a", "offset": 285, "end": 0, "limit": 30})),
            json!({"path": "a", "offset": 285, "limit": 30})
        );
    }

    #[test]
    fn what_is_not_understood_is_left_for_the_validator() {
        // An unknown key stays, so the schema error names it.
        assert_eq!(
            c(json!({"path": "a", "offset": 325, "t": 0, "limit": 120})),
            json!({"path": "a", "offset": 325, "t": 0, "limit": 120})
        );
        // An end before the start is not a range.
        assert_eq!(
            c(json!({"path": "a", "offset": 50, "end": 3})),
            json!({"path": "a", "offset": 50, "end": 3})
        );
        // Negative values are not ranges and keep their sign.
        assert_eq!(
            c(json!({"path": "a", "limit": "-1"})),
            json!({"path": "a", "limit": "-1"})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": "-50"})),
            json!({"path": "a", "offset": "-50"})
        );
        // No overflow at the extremes.
        assert_eq!(
            c(json!({"path": "a", "offset": 0, "end": u64::MAX})),
            json!({"path": "a", "offset": 0, "limit": u64::MAX})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": format!("0, {}", u64::MAX)})),
            json!({"path": "a", "offset": 0, "limit": u64::MAX})
        );
    }

    #[test]
    fn a_range_packed_into_offset_is_read_as_a_range() {
        assert_eq!(
            c(json!({"path": "a", "offset": "560, 590"})),
            json!({"path": "a", "offset": 560, "limit": 31})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": "[560, 590]"})),
            json!({"path": "a", "offset": 560, "limit": 31})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": "1, limit 1"})),
            json!({"path": "a", "offset": 1, "limit": 1})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": "40"})),
            json!({"path": "a", "offset": 40})
        );
        assert_eq!(
            c(json!({"path": "a", "limit": "20"})),
            json!({"path": "a", "limit": 20})
        );
    }

    #[test]
    fn an_explicit_limit_wins_and_nonsense_is_left_for_the_validator() {
        assert_eq!(
            c(json!({"path": "a", "offset": "10, 90", "limit": 5})),
            json!({"path": "a", "offset": 10, "limit": 5})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": "start"})),
            json!({"path": "a", "offset": "start"})
        );
        assert_eq!(
            c(json!({"path": "a", "offset": 3})),
            json!({"path": "a", "offset": 3})
        );
    }
}

#[cfg(all(test, unix))]
mod group_tests {
    use super::write_file_atomic;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_rewritten_file_keeps_its_group() {
        let dir = std::env::temp_dir().join(format!("pipi-group-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.php");
        std::fs::write(&f, "old").unwrap();
        // A group a new file in this folder would not get.
        let fresh = std::fs::metadata(&f).unwrap().gid();
        let mut groups = [0 as libc::gid_t; 256];
        // SAFETY: the buffer holds as many entries as the length passed.
        let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        let other = groups[..usize::try_from(n).unwrap_or(0)]
            .iter()
            .copied()
            // Root may give a file to any group.
            .chain((unsafe { libc::geteuid() } == 0).then_some(fresh + 1))
            .find(|g| *g != fresh && std::os::unix::fs::chown(&f, None, Some(*g)).is_ok());
        let Some(group) = other else {
            eprintln!("skipping: this user is in no second group");
            return;
        };
        write_file_atomic(&f, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        assert_eq!(std::fs::metadata(&f).unwrap().gid(), group);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
