//! What the model is told about where it runs: a short environment block and the working rules
//! for code, appended to the system prompt of every turn (workers included).
//!
//! The block stays the same between turns of a session (same folder, same day), so it does not
//! break the prompt cache. `PIPISHRIMP_NO_ENV_PROMPT=1` leaves it out.

use std::path::{Path, PathBuf};

pub const DISABLE_ENV: &str = "PIPISHRIMP_NO_ENV_PROMPT";

/// How to work on code. Kept short: every line is paid for on every request.
pub const WORKING_RULES: &str = "\
## Working on code
- Find before reading: search_files (a regex, optionally a glob such as `*.rs`) or glob_search, then read_file with offset/limit around what matters instead of whole large files.
- Read the code you are about to change; edit_file with an old_text that is unique in the file. Follow the project's existing style and change only what the task needs.
- For a bug, reproduce it first when that is cheap (a test or a one-line command), fix it, then run the reproduction again.
- After changing code, run the narrowest relevant test or build and read the result. Never say something passes without having run it; if you could not check, say so.
- When a command fails, read the error and change something before running it again.
- Finish with a short summary: what changed (files), how it was checked, and anything left open.";

pub fn disabled() -> bool {
    std::env::var(DISABLE_ENV).is_ok_and(|v| v == "1")
}

/// The environment block plus [`WORKING_RULES`].
pub fn system_block(work_dir: Option<&str>) -> String {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    format!(
        "{}\n\n{WORKING_RULES}",
        environment(work_dir.map(Path::new), &today)
    )
}

fn environment(work_dir: Option<&Path>, today: &str) -> String {
    let mut lines = vec!["## Environment".to_string()];
    if let Some(dir) = work_dir {
        lines.push(format!("- Working folder: {}", dir.display()));
        match git_repo(dir) {
            Some((root, branch)) => {
                let branch = branch.map(|b| format!(", branch {b}")).unwrap_or_default();
                if root == dir {
                    lines.push(format!("- Git repository: yes{branch}"));
                } else {
                    lines.push(format!(
                        "- Git repository: yes (root {}){branch}",
                        root.display()
                    ));
                }
            }
            None => lines.push("- Git repository: no".into()),
        }
        let tools = project_tools(dir);
        if !tools.is_empty() {
            lines.push(format!("- Project files: {}", tools.join(", ")));
        }
    }
    let shell = std::env::var("SHELL")
        .ok()
        .and_then(|s| s.rsplit('/').next().map(str::to_string))
        .filter(|s| !s.is_empty());
    lines.push(format!(
        "- Platform: {} {}{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        shell.map(|s| format!(", shell {s}")).unwrap_or_default()
    ));
    lines.push(format!("- Date: {today}"));
    lines.join("\n")
}

/// The repository root above `dir` and its checked-out branch (`None` when detached).
fn git_repo(dir: &Path) -> Option<(PathBuf, Option<String>)> {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        let dot = d.join(".git");
        if dot.is_dir() {
            let head = std::fs::read_to_string(dot.join("HEAD")).unwrap_or_default();
            let branch = head
                .trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string);
            return Some((d.to_path_buf(), branch));
        }
        if dot.is_file() {
            // A worktree or submodule: `.git` is a file pointing at the real git dir.
            return Some((d.to_path_buf(), None));
        }
        cur = d.parent();
    }
    None
}

/// Build and package files at the top of the folder: a hint which commands the project uses.
fn project_tools(dir: &Path) -> Vec<&'static str> {
    const KNOWN: &[(&str, &str)] = &[
        ("Cargo.toml", "Cargo.toml (cargo)"),
        ("pnpm-lock.yaml", "pnpm-lock.yaml (pnpm)"),
        ("yarn.lock", "yarn.lock (yarn)"),
        ("bun.lockb", "bun.lockb (bun)"),
        ("package-lock.json", "package-lock.json (npm)"),
        ("package.json", "package.json"),
        ("uv.lock", "uv.lock (uv)"),
        ("poetry.lock", "poetry.lock (poetry)"),
        ("pyproject.toml", "pyproject.toml"),
        ("requirements.txt", "requirements.txt (pip)"),
        ("go.mod", "go.mod (go)"),
        ("Gemfile", "Gemfile (bundler)"),
        ("pom.xml", "pom.xml (maven)"),
        ("build.gradle", "build.gradle (gradle)"),
        ("build.gradle.kts", "build.gradle.kts (gradle)"),
        ("Package.swift", "Package.swift (swift)"),
        ("CMakeLists.txt", "CMakeLists.txt (cmake)"),
        ("Makefile", "Makefile (make)"),
    ];
    KNOWN
        .iter()
        .filter(|(f, _)| dir.join(f).is_file())
        .map(|(_, label)| *label)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repo_with_a_rust_project() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let e = environment(Some(dir.path()), "2026-12-07");
        assert!(e.contains("- Git repository: yes, branch main"), "{e}");
        assert!(e.contains("- Project files: Cargo.toml (cargo)"), "{e}");
        assert!(e.contains("- Date: 2026-12-07"), "{e}");
        let sub = environment(Some(&dir.path().join("sub")), "2026-12-07");
        assert!(sub.contains("- Git repository: yes (root "), "{sub}");
        assert!(!sub.contains("Project files"), "{sub}");
    }

    #[test]
    fn no_folder_and_no_repo() {
        let e = environment(None, "2026-12-07");
        assert!(
            !e.contains("Working folder") && e.contains("- Platform: "),
            "{e}"
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(environment(Some(dir.path()), "d").contains("- Git repository: no"));
    }

    #[test]
    fn the_block_is_stable_for_the_same_folder_and_day() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_str();
        assert_eq!(system_block(p), system_block(p));
        assert!(system_block(p).contains("## Working on code"));
    }
}
