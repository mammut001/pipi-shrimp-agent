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

/// Commit everything in the worktree. `None` when the agent changed nothing since `base`
/// (a commit the agent made itself is a change too, though the worktree is then clean).
pub fn commit_all(wt: &Path, message: &str, base: &str, branch: &str) -> Result<Option<String>> {
    // Where HEAD is, clean or not: a HEAD that is not on top of the base (reset to an older
    // commit) is no result; one off the experiment branch (detached, another branch) is brought
    // back onto it, keeping the working tree, so the branch that is kept holds what is scored.
    let at = head(wt)?;
    if git(wt, &["merge-base", "--is-ancestor", base, &at]).is_err() {
        return Ok(None);
    }
    let on_branch =
        git(wt, &["symbolic-ref", "-q", "--short", "HEAD"]).is_ok_and(|b| b.trim() == branch);
    if !on_branch {
        git(wt, &["checkout", "-q", "-B", branch])?;
    }
    git(wt, &["add", "-A"])?;
    if git(wt, &["status", "--porcelain"])?.is_empty() {
        return Ok((at != base).then_some(at));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        sh(d.path(), "git init -q -b main");
        d
    }

    fn repo_with_commit() -> tempfile::TempDir {
        let d = repo();
        std::fs::write(d.path().join("a.txt"), "1").unwrap();
        sh(
            d.path(),
            "git add -A && git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -q -m init",
        );
        d
    }

    #[test]
    fn toplevel_finds_the_root_from_a_subdirectory_and_rejects_non_repos() {
        let d = repo();
        let sub = d.path().join("x/y");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            toplevel(&sub).unwrap().canonicalize().unwrap(),
            d.path().canonicalize().unwrap()
        );
        let plain = tempfile::tempdir().unwrap();
        let e = toplevel(plain.path()).unwrap_err().to_string();
        assert!(e.contains("is not inside a git repository"), "{e}");
    }

    #[test]
    fn head_needs_a_commit() {
        let d = repo();
        assert!(head(d.path())
            .unwrap_err()
            .to_string()
            .contains("no commits yet"));
        let d = repo_with_commit();
        assert_eq!(head(d.path()).unwrap().len(), 40);
    }

    #[test]
    fn highest_exp_branch_ignores_other_branches_and_non_numbers() {
        let d = repo_with_commit();
        assert_eq!(highest_exp_branch(d.path()), 0);
        sh(
            d.path(),
            "git branch research/exp-3 && git branch research/exp-10 && git branch research/exp-x && git branch feature/exp-99",
        );
        assert_eq!(
            highest_exp_branch(d.path()),
            10,
            "numeric, not lexical, order"
        );
    }

    #[test]
    fn branch_lifecycle() {
        let d = repo_with_commit();
        assert!(!branch_exists(d.path(), "research/exp-1"));
        sh(d.path(), "git branch research/exp-1");
        assert!(branch_exists(d.path(), "research/exp-1"));
        branch_delete(d.path(), "research/exp-1");
        assert!(!branch_exists(d.path(), "research/exp-1"));
        branch_delete(d.path(), "research/exp-1"); // deleting a missing branch is harmless
    }

    #[test]
    fn dirty_means_changes_the_experiments_would_miss() {
        let d = repo_with_commit();
        assert!(!is_dirty(d.path()));
        std::fs::write(d.path().join("new.txt"), "x").unwrap();
        assert!(is_dirty(d.path()), "untracked files count");
        std::fs::remove_file(d.path().join("new.txt")).unwrap();
        std::fs::write(d.path().join("a.txt"), "2").unwrap();
        assert!(is_dirty(d.path()), "edits count");
        // not a repository: not dirty (the caller reports that error elsewhere)
        assert!(!is_dirty(tempfile::tempdir().unwrap().path()));
    }

    #[test]
    fn the_state_dir_is_excluded_once_without_touching_gitignore() {
        let d = repo_with_commit();
        std::fs::create_dir_all(d.path().join(".pipishrimp/research")).unwrap();
        std::fs::write(d.path().join(".pipishrimp/research/log.jsonl"), "{}").unwrap();
        assert!(is_dirty(d.path()), "visible before the exclude");
        exclude_state_dir(d.path()).unwrap();
        exclude_state_dir(d.path()).unwrap();
        assert!(!is_dirty(d.path()), "hidden afterwards");
        let ex = std::fs::read_to_string(d.path().join(".git/info/exclude")).unwrap();
        assert_eq!(ex.matches(".pipishrimp/").count(), 1, "idempotent: {ex}");
        assert!(!d.path().join(".gitignore").exists());
    }

    #[test]
    fn exclude_keeps_existing_lines_even_without_a_trailing_newline() {
        let d = repo_with_commit();
        let p = d.path().join(".git/info/exclude");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "*.log").unwrap();
        exclude_state_dir(d.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "*.log\n.pipishrimp/\n"
        );
    }

    #[test]
    fn worktrees_are_added_committed_and_removed_cleanly() {
        let d = repo_with_commit();
        let wt = d.path().join("wt/exp-1");
        let base = head(d.path()).unwrap();
        worktree_add(d.path(), &wt, Some("research/exp-1"), &base).unwrap();
        assert!(wt.join("a.txt").exists());
        assert!(branch_exists(d.path(), "research/exp-1"));

        // nothing changed: nothing to commit
        assert_eq!(
            commit_all(&wt, "exp 1", &base, "research/exp-1").unwrap(),
            None
        );
        // a change commits (no git identity configured here: commit_all brings its own)
        std::fs::write(wt.join("a.txt"), "2").unwrap();
        std::fs::write(wt.join("b.txt"), "new").unwrap();
        let sha = commit_all(&wt, "exp 1", &base, "research/exp-1")
            .unwrap()
            .expect("a commit");
        assert_eq!(sha.len(), 40);
        assert_ne!(sha, base);
        assert_eq!(
            head(d.path()).unwrap(),
            base,
            "the main checkout did not move"
        );

        worktree_remove(d.path(), &wt);
        assert!(!wt.exists());
        // the commit survives on its branch until the branch is deleted
        assert!(branch_exists(d.path(), "research/exp-1"));

        // the agent committed its change itself: the worktree is clean, but it is a change
        let wt2 = d.path().join("wt/exp-2");
        worktree_add(d.path(), &wt2, Some("research/exp-2"), &base).unwrap();
        std::fs::write(wt2.join("a.txt"), "3").unwrap();
        sh(
            &wt2,
            "git -c user.name=a -c user.email=a@a commit -qam mine",
        );
        let own = commit_all(&wt2, "exp 2", &base, "research/exp-2")
            .unwrap()
            .expect("its own commit");
        assert_ne!(own, base);
        worktree_remove(d.path(), &wt2);

        // HEAD detached with a commit and one more edit left: the branch ends up holding both
        let wt3 = d.path().join("wt/exp-3");
        worktree_add(d.path(), &wt3, Some("research/exp-3"), &base).unwrap();
        sh(
            &wt3,
            "git checkout -q --detach && echo 4 > a.txt && git -c user.name=a -c user.email=a@a commit -qam off && echo 5 > b.txt",
        );
        let sha = commit_all(&wt3, "exp 3", &base, "research/exp-3")
            .unwrap()
            .expect("a commit");
        assert_eq!(
            git(d.path(), &["rev-parse", "research/exp-3"])
                .unwrap()
                .trim(),
            sha
        );
        worktree_remove(d.path(), &wt3);
        // reset to an older commit than the base is no result
        let wt4 = d.path().join("wt/exp-4");
        worktree_add(d.path(), &wt4, Some("research/exp-4"), &own).unwrap();
        sh(&wt4, "git reset -q --hard HEAD~1 && echo 9 > c.txt");
        assert_eq!(
            commit_all(&wt4, "exp 4", &own, "research/exp-4").unwrap(),
            None
        );
        worktree_remove(d.path(), &wt4);
    }

    #[test]
    fn detached_worktrees_create_no_branch() {
        let d = repo_with_commit();
        let wt = d.path().join("wt/detached");
        worktree_add(d.path(), &wt, None, &head(d.path()).unwrap()).unwrap();
        assert!(wt.join("a.txt").exists());
        assert_eq!(highest_exp_branch(d.path()), 0);
        worktree_remove(d.path(), &wt);
        assert!(!wt.exists());
    }
}
