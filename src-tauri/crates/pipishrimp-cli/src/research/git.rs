//! Thin `git` wrappers for the research loop (one experiment = one worktree).

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| "could not run git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Repository root containing `dir`.
pub fn toplevel(dir: &Path) -> Result<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .map_err(|_| anyhow::anyhow!("{} is not inside a git repository", dir.display()))
}

pub fn head(repo: &Path) -> Result<String> {
    git(repo, &["rev-parse", "--verify", "HEAD"]).map_err(|_| {
        anyhow::anyhow!(
            "this repository has no commits yet; commit once so experiments have a starting point"
        )
    })
}

/// Highest N among existing `research/exp-N` branches (0 when there are none).
pub fn highest_exp_branch(repo: &Path) -> u32 {
    git(
        repo,
        &[
            "branch",
            "--list",
            "research/exp-*",
            "--format=%(refname:short)",
        ],
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|l| l.trim().strip_prefix("research/exp-")?.parse::<u32>().ok())
    .max()
    .unwrap_or(0)
}

/// Uncommitted or untracked changes in the main checkout (experiments branch from HEAD, so
/// these would be silently left out; `.pipishrimp/` is excluded from the listing).
pub fn is_dirty(repo: &Path) -> bool {
    git(repo, &["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Keep `.pipishrimp/` out of `git status` without touching the user's .gitignore.
pub fn exclude_state_dir(repo: &Path) -> Result<()> {
    let path = git(repo, &["rev-parse", "--git-path", "info/exclude"])?;
    let path = if Path::new(&path).is_absolute() {
        PathBuf::from(path)
    } else {
        repo.join(path)
    };
    let cur = std::fs::read_to_string(&path).unwrap_or_default();
    if !cur.lines().any(|l| l.trim() == ".pipishrimp/") {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let sep = if cur.is_empty() || cur.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        std::fs::write(&path, format!("{cur}{sep}.pipishrimp/\n"))?;
    }
    Ok(())
}

/// New worktree at `path`. `branch: Some(b)` creates branch `b` there; `None` is detached.
pub fn worktree_add(repo: &Path, path: &Path, branch: Option<&str>, base: &str) -> Result<()> {
    let p = path.to_string_lossy();
    match branch {
        Some(b) => git(repo, &["worktree", "add", "-q", "-b", b, &p, base])?,
        None => git(repo, &["worktree", "add", "-q", "--detach", &p, base])?,
    };
    Ok(())
}

pub fn worktree_remove(repo: &Path, path: &Path) {
    let p = path.to_string_lossy();
    let _ = git(repo, &["worktree", "remove", "--force", &p]);
    let _ = std::fs::remove_dir_all(path);
    let _ = git(repo, &["worktree", "prune"]);
}

pub fn branch_delete(repo: &Path, branch: &str) {
    let _ = git(repo, &["branch", "-D", branch]);
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
}

/// Commit everything in the worktree. `None` when the agent changed nothing.
pub fn commit_all(wt: &Path, message: &str) -> Result<Option<String>> {
    git(wt, &["add", "-A"])?;
    if git(wt, &["status", "--porcelain"])?.is_empty() {
        return Ok(None);
    }
    git(
        wt,
        &[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=pipishrimp",
            "-c",
            "user.email=research@pipishrimp.local",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            message,
        ],
    )?;
    Ok(Some(head(wt)?))
}
