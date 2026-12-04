//! Path-sandboxed file helpers used by the file tools (no Tauri dependency).
use crate::path_security::is_within_dir;
use crate::models::FileResponse;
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

/// Allowed root directories for file operations (path sandbox)
pub fn allowed_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        roots.push(home);
    }
    // Also allow /tmp for temporary file operations
    roots.push(PathBuf::from("/tmp"));
    // macOS surfaces temp files under /var/folders, not /tmp
    roots.push(std::env::temp_dir());
    roots
}

/**
 * Expand ~ to home directory and validate path is within sandbox
 *
 * Converts paths like "~/Desktop" to "/Users/username/Desktop"
 * and ensures the resolved path is inside an allowed root directory.
 * This prevents path traversal attacks like "../../../etc/passwd".
 *
 * SECURITY: Even if HOME is set to a malicious path, we validate that
 * the final resolved path is within an allowed root directory.
 */
pub fn expand_home(path: &str) -> PathBuf {
    let path = crate::tools::shell_profile::normalize_windows_native_path(path);
    if path.starts_with("~") {
        if let Some(home) = dirs::home_dir() {
            let home_str = home.to_string_lossy();
            let expanded = PathBuf::from(path.replacen("~", &home_str, 1));
            // AUDIT-FIX [fix-1#1-fb] — Use the shared `is_within_dir` helper
            // (sibling-prefix safe) instead of the raw `starts_with`. A naive
            // starts_with would let `~/Desktop-evil` slip past when the home
            // root is `~/Desktop`.
            let allowed = allowed_roots();
            if allowed.iter().any(|root| is_within_dir(&expanded, root)) {
                return expanded;
            }
            // If expanded path is not in allowed roots, fall through to
            // path without expansion (will likely fail later validation)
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

    if !crate::path_security::sandbox_enabled() {
        return Ok(());
    }
    let roots = allowed_roots();
    // AUDIT-FIX [fix-1#1-fc] — Same fix for the fallback HOME/ /tmp check.
    let is_allowed = roots.iter().any(|root| is_within_dir(canonical, root));
    if !is_allowed {
        return Err(AppError::FileError(format!(
            "Access denied: path '{}' is outside allowed directories (HOME, /tmp)",
            original_path
        )));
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

pub fn write_file_for_tool(
    path: &str,
    content: &str,
    work_dir: Option<&str>,
) -> Result<String, LocalFileToolError> {
    let expanded_path = resolve_path(path, work_dir)
        .map_err(|e| build_local_file_tool_error(path, "write file", e.to_string()))?;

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
