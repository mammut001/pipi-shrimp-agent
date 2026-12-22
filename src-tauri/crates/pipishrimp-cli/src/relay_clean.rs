//! `pipishrimp relay-clean`: remove what finished relay runs left behind.
//!
//! A relay run leaves a temporary worktree and a `relay/...` branch for review. Worktrees of runs older
//! than a few days are removed (the branch keeps the work); a branch is deleted only when it holds
//! nothing the user lacks: no commit beyond its base, or already merged into the repository's HEAD.
//! Without `--yes` it only says what it would do.

use std::io::Write;
use std::path::Path;

use pipishrimp_core::external::git;
use serde_json::Value;

use crate::relay_log::{alive, runs};

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What to do with one run's leftovers.
#[derive(Debug, PartialEq)]
pub struct Plan {
    pub id: String,
    pub remove_worktree: Option<String>,
    pub delete_branch: Option<(String, &'static str)>,
}

pub fn plan(root: &Path, older_than_days: u64) -> Vec<Plan> {
    let cutoff = now().saturating_sub(older_than_days * 86_400);
    let mut out = Vec::new();
    for r in runs(root) {
        let (Some(id), Some(repo), Some(branch)) =
            (r["id"].as_str(), r["repo"].as_str(), r["branch"].as_str())
        else {
            continue;
        };
        let started = r["started"].as_u64().unwrap_or(u64::MAX);
        if started > cutoff {
            continue; // too recent to judge
        }
        // A dead process will not finish. Unknown (no pid, or not Unix) stays until we can tell.
        if r["finished"].as_bool() != Some(true) && alive(&r) != Some(false) {
            continue;
        }
        let repo = Path::new(repo);
        if !repo.is_dir() || !branch.starts_with("relay/") {
            continue;
        }
        let remove_worktree = r["worktree"]
            .as_str()
            .filter(|w| Path::new(w).is_dir())
            .map(str::to_string);
        let exists = !git(repo, &["rev-parse", "--verify", "-q", branch])
            .trim()
            .is_empty();
        let delete_branch = if !exists {
            None
        } else {
            let base = r["base"].as_str().unwrap_or("");
            let ahead = git(repo, &["rev-list", "--count", &format!("{base}..{branch}")]);
            let merged = git(repo, &["branch", "--merged", "HEAD", "--list", branch]);
            if !base.is_empty() && ahead.trim() == "0" {
                Some((branch.to_string(), "no commits of its own"))
            } else if merged.contains(branch) {
                Some((branch.to_string(), "already merged into HEAD"))
            } else {
                None
            }
        };
        if remove_worktree.is_some() || delete_branch.is_some() {
            out.push(Plan {
                id: id.to_string(),
                remove_worktree,
                delete_branch,
            });
        }
    }
    out
}

/// Print the plan; with `yes` also carry it out. Returns the exit code.
pub fn run<W: Write>(w: &mut W, root: &Path, older_than_days: u64, yes: bool) -> i32 {
    let plans = plan(root, older_than_days);
    if plans.is_empty() {
        let _ = writeln!(w, "nothing to clean (runs older than {older_than_days} day(s) with a worktree or a branch that holds nothing new)");
        return 0;
    }
    let all = runs(root);
    for p in &plans {
        let r: &Value = all
            .iter()
            .find(|r| r["id"] == p.id.as_str())
            .unwrap_or(&Value::Null);
        let repo = r["repo"].as_str().unwrap_or("");
        let _ = writeln!(w, "{}", p.id);
        if let Some(wt) = &p.remove_worktree {
            let _ = writeln!(w, "  worktree  {wt}{}", if yes { "  removed" } else { "" });
            if yes {
                git(Path::new(repo), &["worktree", "unlock", wt]);
                git(
                    Path::new(repo),
                    &["worktree", "remove", "--force", "--force", wt],
                );
                let _ = std::fs::remove_dir_all(wt);
                git(Path::new(repo), &["worktree", "prune"]);
            }
        }
        if let Some((b, why)) = &p.delete_branch {
            let _ = writeln!(
                w,
                "  branch    {b} ({why}){}",
                if yes { "  deleted" } else { "" }
            );
            if yes {
                git(Path::new(repo), &["branch", "-D", b]);
            }
        }
    }
    if !yes {
        let _ = writeln!(
            w,
            "\nThis was a preview. Run `pipishrimp relay-clean --yes` to do it. Branches that hold work you have not merged are never deleted."
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_log::RunLog;
    use serde_json::json;

    fn g(dir: &Path, a: &[&str]) -> String {
        git(dir, a)
    }

    fn repo() -> tempfile::TempDir {
        let r = tempfile::tempdir().unwrap();
        g(r.path(), &["init", "-q", "-b", "main"]);
        g(r.path(), &["config", "user.email", "t@t"]);
        g(r.path(), &["config", "user.name", "t"]);
        std::fs::write(r.path().join("a"), "1").unwrap();
        g(r.path(), &["add", "-A"]);
        g(r.path(), &["commit", "-q", "-m", "base"]);
        r
    }

    /// A finished run whose branch is `branch`, made `days` days ago.
    fn record(root: &Path, repo: &Path, branch: &str, worktree: &str, days: u64) {
        let base = g(repo, &["rev-parse", "main"]).trim().to_string();
        let mut l = RunLog::create(
            root,
            branch,
            json!({"repo": repo.display().to_string(), "base": base, "branch": branch, "worktree": worktree}),
        )
        .unwrap();
        l.finish(true);
        let p = l.dir().join("run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["started"] = json!(now() - days * 86_400);
        std::fs::write(p, v.to_string()).unwrap();
    }

    #[test]
    fn old_empty_branch_and_its_worktree_go_but_unmerged_work_stays() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        // run A: empty branch with a worktree
        let wa = tmp.path().join("wa");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/1-1-0",
                wa.to_str().unwrap(),
                "main",
            ],
        );
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        // run B: branch with a commit nobody merged
        let wb = tmp.path().join("wb");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/2-2-0",
                wb.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(wb.join("b"), "work").unwrap();
        g(&wb, &["add", "-A"]);
        g(&wb, &["commit", "-q", "-m", "agent work"]);
        record(
            root.path(),
            r.path(),
            "relay/2-2-0",
            wb.to_str().unwrap(),
            10,
        );
        // run C: recent
        record(root.path(), r.path(), "relay/3-3-0", "/nonexistent", 0);

        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 2, "{plans:?}");
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        assert!(!wa.exists() && !wb.exists(), "worktrees removed");
        let branches = g(r.path(), &["branch", "--list", "relay/*"]);
        assert!(!branches.contains("relay/1-1-0"), "{branches}");
        assert!(
            branches.contains("relay/2-2-0"),
            "unmerged work must stay: {branches}"
        );
        // a second pass has nothing left to do for A, and B only had its worktree
        assert!(plan(root.path(), 3)
            .iter()
            .all(|p| p.delete_branch.is_none()));
    }

    #[test]
    fn preview_changes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/1-1-0",
                wa.to_str().unwrap(),
                "main",
            ],
        );
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, false);
        assert!(wa.exists());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
        assert!(String::from_utf8(out).unwrap().contains("preview"));
    }

    /// A run that was not finished. `pid` of `None` removes the pid `create` recorded.
    fn open_record(
        root: &Path,
        repo: &Path,
        branch: &str,
        worktree: &str,
        days: u64,
        pid: Option<u64>,
    ) {
        let base = g(repo, &["rev-parse", "main"]).trim().to_string();
        let l = RunLog::create(
            root,
            branch,
            json!({
                "repo": repo.display().to_string(),
                "base": base,
                "branch": branch,
                "worktree": worktree,
            }),
        )
        .unwrap();
        let p = l.dir().join("run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["started"] = json!(now().saturating_sub(days * 86_400));
        v["finished"] = json!(false);
        match pid {
            Some(pid) => v["pid"] = json!(pid),
            None => {
                v.as_object_mut().unwrap().remove("pid");
            }
        }
        std::fs::write(p, v.to_string()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_unfinished_run_is_cleaned_once_it_is_old_enough() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/1-1-0",
                wa.to_str().unwrap(),
                "main",
            ],
        );
        open_record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
            Some(0x7fff_fff0),
        );
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
        assert!(plans[0].remove_worktree.is_some());

        // Same run, but started just now: still too recent.
        let p = root.path().join("relay-1-1-0/run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["started"] = json!(now());
        std::fs::write(p, v.to_string()).unwrap();
        assert!(plan(root.path(), 3).is_empty());
    }

    #[test]
    fn an_unfinished_run_with_an_unknown_process_is_not_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/4-4-0",
                wa.to_str().unwrap(),
                "main",
            ],
        );
        open_record(
            root.path(),
            r.path(),
            "relay/4-4-0",
            wa.to_str().unwrap(),
            10,
            None,
        );
        assert!(
            plan(root.path(), 3).is_empty(),
            "cannot tell if it is alive, so it stays"
        );
        assert!(wa.exists());
    }
}
