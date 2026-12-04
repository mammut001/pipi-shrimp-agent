/// Resolve the project root: during `tauri dev` cwd is `src-tauri/`,
/// so we walk up one level if the cwd ends with "src-tauri".
fn project_root() -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    if cwd.file_name().map(|n| n == "src-tauri").unwrap_or(false) {
        cwd.parent().unwrap_or(&cwd).to_path_buf()
    } else {
        cwd
    }
}

/// Return the resolved project root used by project-relative helpers.
#[tauri::command]
pub fn get_project_root() -> Result<String, String> {
    Ok(project_root().to_string_lossy().to_string())
}
