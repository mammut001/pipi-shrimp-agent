//! `pipishrimp relay-clean`: remove what finished relay runs left behind.
//!
//! A relay run leaves a temporary worktree and a `relay/...` branch for review. Worktrees of runs older
//! than a few days are removed (the branch keeps the work); a branch is deleted only when it holds
//! nothing the user lacks: no commit beyond its base, or already merged into a branch that is not
//! relay's. One named run is taken whatever its age. A worktree that still has uncommitted work, or commits that exist only on a detached HEAD, is the
//! only copy: it and its branch stay, and the run is named so the user can look. Without `--yes` it
//! only says what it would do.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use pipishrimp_core::external::{worktree_place, GIT_REPO_VARS};
use serde_json::Value;

use crate::relay_log::{
    ago, alive, is_interrupted, pick_run, runs, still_running, try_runs, write_private, RunPick,
};
use crate::relay_remote::sh_quote;

pub(crate) const DEFAULT_DAYS: u64 = 3;
/// Worktrees without a record named for each place.
const MAX_ORPHANS: usize = 20;
/// Maximum runs taken by `relay-clean <run>` when following `resumed_from` (including the named run).
const MAX_LINEAGE: usize = 20;
const STILL_RUNNING: &str = "its agent or check is still running; see `pipishrimp relay-status`";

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

/// A run we will not touch. One line of output names `path` and `reason`.
struct Hold {
    id: String,
    path: String,
    reason: &'static str,
}

/// `git` in `dir`, with the exit status. The shared helper returns an empty string on failure,
/// which is what `status` prints for a clean tree, so it cannot be used for these checks.
/// `GIT_CEILING_DIRECTORIES` stops a directory that is not a repository from attaching to a
/// checkout above it and looking dirty or clean for the wrong reason.
fn git_cmd(dir: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .stdin(std::process::Stdio::null())
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    if let Some(parent) = dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd.args(args).output().ok()
}

fn git_ok(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_cmd(dir, args)?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_code(dir: &Path, args: &[&str]) -> Option<i32> {
    git_cmd(dir, args)?.status.code()
}

/// Why `wt` must stay, if it must. Ignored files (build output) are not changes.
/// `None` only when the directory is already gone, or git could be read and there is nothing
/// here that the branch does not have. A missing directory is not "could not read": there is
/// nothing left to lose, and the branch decision can stand.
fn hold_reason(repo: &Path, wt: &Path) -> Option<&'static str> {
    if !wt.exists() || emptied(repo, wt) {
        return None;
    }
    if git_is_gone(wt)
        && only_directories(wt) == Some(false)
        && git_lists_worktree(repo, wt) == Some(true)
    {
        return Some(".git is gone, probably removed by the system's clean-up of old temp files; delete the directory yourself if you do not need it");
    }
    let status = match git_cmd(
        wt,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    ) {
        Some(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => return Some("could not read the worktree"),
    };
    if !status.trim().is_empty() && !carried_over(wt) {
        return Some("uncommitted changes");
    }
    if let Some(reason) = nested_repo_reason(wt) {
        return Some(reason);
    }
    match detached_commits_unreferenced(wt) {
        Some(true) => Some("detached HEAD has commits not on any branch"),
        Some(false) => None,
        None => Some("could not read the worktree"),
    }
}

/// Whether a `--resume` of this worktree's run committed everything that is uncommitted here: each
/// such path is the same in that commit, which a branch still reaches.
fn carried_over(wt: &Path) -> bool {
    let Some(branch) = git_ok(wt, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return false;
    };
    let id = branch.trim().replace('/', "-");
    let subject = format!("relay resume: uncommitted changes from {id}");
    let grep = format!("--grep={subject}");
    let Some(commits) = git_ok(
        wt,
        &[
            "log",
            "--branches",
            "--remotes",
            "--fixed-strings",
            &grep,
            "--format=%H %s",
        ],
    ) else {
        return false;
    };
    let Some(status) = git_ok(
        wt,
        &[
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    ) else {
        return false;
    };
    commits
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, s)| *s == subject)
        .any(|(commit, _)| {
            status
                .split('\0')
                .filter(|entry| !entry.is_empty())
                .all(|entry| match (entry.get(..2), entry.get(3..)) {
                    (Some(xy), Some(path)) => same_as_in(wt, commit, xy, path),
                    _ => false,
                })
        })
}

/// Whether `path`, on disk and where something is staged in the index too, is what `commit` holds.
/// Deleted in both counts. Anything that cannot be told is not the same.
fn same_as_in(wt: &Path, commit: &str, xy: &str, path: &str) -> bool {
    // A name that is not UTF-8 was not read as it is.
    if path.contains('\u{FFFD}') {
        return false;
    }
    // `<mode> <type> <object>\t<path>` from a tree, `<mode> <object> <stage>\t<path>` from the index.
    let entry = |text: &str, object: usize| {
        let (meta, _) = text.split('\0').next()?.split_once('\t')?;
        let fields: Vec<&str> = meta.split(' ').collect();
        Some((fields.first()?.to_string(), fields.get(object)?.to_string()))
    };
    let Some(tree) = git_ok(
        wt,
        &["--literal-pathspecs", "ls-tree", "-z", commit, "--", path],
    ) else {
        return false;
    };
    let committed = entry(&tree, 2);
    if !xy.starts_with([' ', '?']) {
        let args = ["--literal-pathspecs", "ls-files", "-s", "-z", "--", path];
        let Some(index) = git_ok(wt, &args) else {
            return false;
        };
        // An unmerged path has one entry for each side.
        if index.matches('\0').count() > 1 || entry(&index, 1) != committed {
            return false;
        }
    }
    let file = wt.join(path);
    let meta = match file.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound && committed.is_none(),
    };
    let Some((mode, object)) = committed else {
        return false;
    };
    if meta.is_symlink() {
        let target = std::fs::read_link(&file);
        let blob = git_cmd(wt, &["cat-file", "blob", &object]);
        mode == "120000"
            && matches!((target, blob), (Ok(t), Some(b))
                if b.status.success() && b.stdout == t.as_os_str().as_encoded_bytes())
    } else {
        meta.is_file()
            && mode
                == if executable(&meta) {
                    "100755"
                } else {
                    "100644"
                }
            && git_ok(wt, &["hash-object", "--", path]).is_some_and(|h| h.trim() == object)
    }
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// A repository inside the worktree is on the branch only as a pointer (a 160000 entry), so
/// `status` can be clean while the worktree holds the only copy of its commits.
fn nested_repo_reason(wt: &Path) -> Option<&'static str> {
    let Some(index) = git_ok(wt, &["ls-files", "-s", "-z"]) else {
        return Some("could not read the worktree");
    };
    for entry in index.split('\0').filter(|e| e.starts_with("160000 ")) {
        let Some((_, path)) = entry.split_once('\t') else {
            continue;
        };
        let inner = wt.join(path);
        // Not checked out: there is no `.git`, and nothing to lose.
        let Ok(dot_git) = std::fs::metadata(inner.join(".git")) else {
            continue;
        };
        if dot_git.is_dir() {
            return Some("has a nested git repository whose files are not on the branch");
        }
        // A submodule: its git directory goes with the worktree. A tag can come from upstream and
        // be on no branch there, so tags alone show nothing.
        let unpushed = git_ok(
            &inner,
            &[
                "rev-list",
                "--max-count=1",
                "HEAD",
                "--exclude=refs/tags/*",
                "--all",
                "--not",
                "--remotes",
            ],
        );
        if unpushed.is_none_or(|s| !s.trim().is_empty()) {
            return Some("has a submodule with commits that are on no remote");
        }
    }
    None
}

fn git_is_gone(wt: &Path) -> bool {
    wt.is_dir()
        && matches!(wt.join(".git").symlink_metadata(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// `Some(true)` when the tree under `dir` holds no file and no link. `None` when it cannot be read.
fn only_directories(dir: &Path) -> Option<bool> {
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() || !only_directories(&entry.path())? {
            return Some(false);
        }
    }
    Some(true)
}

/// The system's clean-up of old temp files took every file, `.git` too, and left the
/// directories. Git still lists the worktree: it is as good as gone.
fn emptied(repo: &Path, wt: &Path) -> bool {
    git_is_gone(wt)
        && only_directories(wt) == Some(true)
        && git_lists_worktree(repo, wt) == Some(true)
        && !worktree_is_locked(repo, wt)
}

/// Remove a tree of empty directories. `remove_dir` refuses one that holds a file.
fn remove_empty_dirs(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_dirs(&entry.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

/// `Some(true)` when HEAD is detached and a commit it reaches is on no branch. Those commits
/// die with the worktree: the relay branch is still at its base.
fn detached_commits_unreferenced(wt: &Path) -> Option<bool> {
    let name = git_ok(wt, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if name.trim() != "HEAD" {
        return Some(false);
    }
    let stray = git_ok(
        wt,
        &["rev-list", "--max-count=1", "HEAD", "--not", "--branches"],
    )?;
    Some(!stray.trim().is_empty())
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    // A directory that is gone is compared by its parent (`/var` is `/private/var` on macOS).
    let real = |p: &Path| {
        p.canonicalize()
            .ok()
            .or_else(|| Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?)))
    };
    match (real(a), real(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn git_lists_worktree(repo: &Path, wt: &Path) -> Option<bool> {
    let text = git_ok(repo, &["worktree", "list", "--porcelain"])?;
    let mut known = false;
    for line in text.lines() {
        let Some(path) = line.strip_prefix("worktree ") else {
            continue;
        };
        if same_path(Path::new(path.trim()), wt) {
            known = true;
        }
    }
    Some(known)
}

/// [`hold_reason`] for a worktree whose directory is gone but which git still lists: a detached
/// HEAD there may be all that reaches its commits.
fn gone_hold_reason(repo: &Path, wt: &Path) -> Option<&'static str> {
    if wt.exists() && !emptied(repo, wt) {
        return None;
    }
    let text = git_ok(repo, &["worktree", "list", "--porcelain"])?;
    let (mut current, mut head, mut detached) = (false, "", false);
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = same_path(Path::new(path.trim()), wt);
        } else if current {
            if let Some(sha) = line.strip_prefix("HEAD ") {
                head = sha.trim();
            } else if line == "detached" {
                detached = true;
            }
        }
    }
    if !detached {
        return None;
    }
    let stray = git_ok(
        repo,
        &["rev-list", "--max-count=1", head, "--not", "--branches"],
    );
    match stray {
        Some(s) if s.trim().is_empty() => None,
        _ => Some("detached HEAD has commits not on any branch"),
    }
}

fn worktree_is_locked(repo: &Path, wt: &Path) -> bool {
    let Some(text) = git_ok(repo, &["worktree", "list", "--porcelain"]) else {
        return false;
    };
    let mut current = false;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = same_path(Path::new(path.trim()), wt);
        } else if current && (line == "locked" || line.starts_with("locked ")) {
            return true;
        }
    }
    false
}

/// A branch of the user's or of a remote, by its full ref name: not one of relay's.
fn is_other_branch(name: &str) -> bool {
    let short = match name.strip_prefix("refs/heads/") {
        Some(branch) => Some(branch),
        None => name
            .strip_prefix("refs/remotes/")
            .and_then(|r| r.split_once('/'))
            .map(|(_, branch)| branch),
    };
    short.is_some_and(|b| !b.starts_with("relay/"))
}

/// The user's branch to compare `relay_branch` against: `started_on` if it exists, else HEAD's
/// branch. Never `relay_branch` itself or another `relay/` branch.
fn user_branch(repo: &Path, r: &Value, relay_branch: &str) -> Option<String> {
    let valid = |name: &str| {
        let full = format!("refs/heads/{name}");
        name != relay_branch
            && is_other_branch(&full)
            && git_ok(repo, &["rev-parse", "--verify", "-q", &full])
                .is_some_and(|rev| !rev.trim().is_empty())
    };
    if let Some(s) = r["started_on"].as_str().filter(|s| !s.is_empty()) {
        if valid(s) {
            return Some(s.to_string());
        }
    }
    let head = git_ok(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let head = head.trim();
    (!head.is_empty() && valid(head)).then(|| head.to_string())
}

/// True when every file `branch` changed relative to `base` has the same content (and mode) on
/// `target`.
fn changes_already_in(repo: &Path, base: &str, branch: &str, target: &str) -> bool {
    if base.is_empty() {
        return false;
    }
    let Some(relay_changed) = git_ok(
        repo,
        &["diff", "--no-renames", "--name-only", "-z", base, branch],
    ) else {
        return false;
    };
    let changed: std::collections::HashSet<&str> = relay_changed
        .split('\0')
        .filter(|s| !s.is_empty())
        .collect();
    if changed.is_empty() {
        return false;
    }
    let Some(still_diff) = git_ok(
        repo,
        &["diff", "--no-renames", "--name-only", "-z", branch, target],
    ) else {
        return false;
    };
    !still_diff
        .split('\0')
        .filter(|s| !s.is_empty())
        .any(|p| changed.contains(p))
}

/// Why `branch` can be deleted without losing commits, if git answers cleanly.
/// Any git error or unclear output keeps the branch.
fn branch_delete_reason(repo: &Path, base: &str, branch: &str) -> Option<&'static str> {
    let rev = git_ok(repo, &["rev-parse", "--verify", "-q", branch])?;
    if rev.trim().is_empty() {
        return None;
    }
    if !base.is_empty() {
        let ahead = git_ok(repo, &["rev-list", "--count", &format!("{base}..{branch}")]);
        if ahead.as_deref().map(str::trim) == Some("0") {
            return Some("no commits of its own");
        }
        let tree = git_ok(
            repo,
            &["rev-parse", "--verify", &format!("{base}^{{tree}}")],
        );
        let trees = git_ok(repo, &["log", "--format=%T", &format!("{base}..{branch}")]);
        if let (Some(tree), Some(trees)) = (tree, trees) {
            if !trees.trim().is_empty() && trees.lines().all(|t| t.trim() == tree.trim()) {
                return Some("no changes of its own");
            }
        }
    }
    // HEAD does not count: detached on the branch's tip, it holds nothing.
    let contains = format!("--contains=refs/heads/{branch}");
    let refs = git_ok(
        repo,
        &[
            "for-each-ref",
            &contains,
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    refs.lines()
        .any(is_other_branch)
        .then_some("already merged")
}

/// `Some(true)` when nothing in `wt` is worth keeping: no tracked file, no untracked file that
/// git does not ignore. A `.git` directory holds objects of its own, so that is not "only
/// ignored files". `None` when git could not say.
fn only_ignored_files(wt: &Path) -> Option<bool> {
    if wt.join(".git").is_dir() {
        return Some(false);
    }
    let tracked = git_ok(wt, &["ls-files"])?;
    if !tracked.trim().is_empty() {
        return Some(false);
    }
    let dirty = git_ok(wt, &["status", "--porcelain", "--untracked-files=all"])?;
    Some(dirty.trim().is_empty())
}

/// `git worktree remove` refused, and the directory is a leftover git no longer lists, holding
/// nothing but ignored files. Anything less sure stays.
fn safe_leftover(repo: &Path, wt: &Path) -> bool {
    git_lists_worktree(repo, wt) == Some(false) && only_ignored_files(wt) == Some(true)
}

/// Remove `wt`. `Err` when it is still on disk and must be kept (and so must the branch).
fn remove_worktree_dir(repo: &Path, wt: &str) -> Result<(), &'static str> {
    let path = Path::new(wt);
    if emptied(repo, path) && remove_empty_dirs(path).is_err() {
        return Err("could not remove the empty directories");
    }
    if !path.exists() {
        // The files are already gone. Drop the registration git still has for this path, and no
        // other: a prune would also drop the user's own worktrees whose disk is not mounted.
        let _ = git_code(repo, &["worktree", "remove", "--force", wt]);
        return match git_lists_worktree(repo, path) {
            Some(true) => Err("git worktree remove refused"),
            _ => Ok(()),
        };
    }
    // Never unlock a worktree: a recorded one only has a lock the user placed on it.
    if worktree_is_locked(repo, path) {
        return Err("locked");
    }
    if git_code(repo, &["worktree", "remove", "--force", wt]) == Some(0) {
        // Git agreed. A directory it left behind is not a refusal.
        if path.exists() && std::fs::remove_dir_all(path).is_err() && path.exists() {
            return Err("git worktree remove refused");
        }
        return Ok(());
    }
    if path.exists() && safe_leftover(repo, path) && std::fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    Err("git worktree remove refused")
}

/// The top of the checkout `dir` is in (relay can be started in a subdirectory, where
/// [`git_cmd`]'s ceiling would hide the repository). `dir` itself when git names none.
fn top_level(dir: PathBuf) -> PathBuf {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(&dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null());
    for var in GIT_REPO_VARS {
        cmd.env_remove(var);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let top = String::from_utf8_lossy(&out.stdout);
            let top = top.trim_end_matches(['\r', '\n']);
            if top.is_empty() {
                dir
            } else {
                PathBuf::from(top)
            }
        }
        _ => dir,
    }
}

/// Where to run git for a recorded run. The directory relay was started from may be gone (a
/// linked worktree removed after its merge): then ask the relay worktree, then the record.
fn run_repo(r: &Value) -> Option<PathBuf> {
    let dir = |key: &str| r[key].as_str().map(PathBuf::from).filter(|p| p.is_dir());
    dir("repo")
        .map(top_level)
        .or_else(|| {
            let common = git_ok(
                &dir("worktree")?,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            Some(PathBuf::from(common.trim())).filter(|p| p.is_dir())
        })
        .or_else(|| dir("git_dir"))
}

/// A killed relay can leave its agent or check running, and that may still write to the worktree.
fn left_running(root: &Path, r: &Value) -> bool {
    r["finished"].as_bool() != Some(true)
        && r["id"]
            .as_str()
            .is_some_and(|id| still_running(&root.join(id)).is_some())
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn exclude_file(repo: &Path) -> Option<PathBuf> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "info/exclude",
    ];
    Some(PathBuf::from(git_ok(repo, &args)?.trim()))
}

fn has_worktree(r: &Value) -> bool {
    r["worktree"]
        .as_str()
        .is_some_and(|w| Path::new(w).is_dir())
}

/// The lines `--link` added to `.git/info/exclude` that nothing needs once the worktree of `r` is
/// gone: what `r` added, and what an earlier run without a worktree added for a path `r` linked.
/// Each comes with the id of the run that recorded it. The worktrees of the runs in `gone` count
/// as removed.
fn spent_excludes(repo: &Path, all: &[Value], r: &Value, gone: &[&str]) -> Vec<(String, String)> {
    let has_worktree =
        |o: &Value| has_worktree(o) && !o["id"].as_str().is_some_and(|id| gone.contains(&id));
    let linked: Vec<String> = strings(&r["link"]).map(|n| format!("/{n}")).collect();
    let mine: Vec<&str> = strings(&r["excluded"]).collect();
    if linked.is_empty() && mine.is_empty() {
        return Vec::new();
    }
    let locked = |w: &str| worktree_is_locked(repo, Path::new(w));
    if r["worktree"].as_str().is_some_and(locked) {
        return Vec::new();
    }
    let Some(file) = exclude_file(repo) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let others: Vec<&Value> = all
        .iter()
        .filter(|o| o["id"] != r["id"])
        .filter(|o| !o["link"].is_null() || !o["excluded"].is_null())
        .filter(|o| {
            run_repo(o)
                .and_then(|repo| exclude_file(&repo))
                .is_some_and(|f| same_path(&f, &file))
        })
        .collect();
    let added = |o: &Value, line: &str| strings(&o["excluded"]).any(|l| l == line);
    let needed = |line: &str| {
        others.iter().any(|o| {
            has_worktree(o)
                && (added(o, line)
                    || strings(&o["link"]).any(|n| line.strip_prefix('/') == Some(n)))
        })
    };
    let own = mine.iter().map(|line| (line.to_string(), &r["id"]));
    let inherited = linked
        .iter()
        .filter(|line| !mine.contains(&line.as_str()))
        .filter_map(|line| {
            let owner = others.iter().find(|o| !has_worktree(o) && added(o, line))?;
            Some((line.clone(), &owner["id"]))
        });
    own.chain(inherited)
        .filter(|(line, _)| !needed(line) && text.lines().any(|l| l == line))
        .filter_map(|(line, id)| Some((line, id.as_str()?.to_string())))
        .collect()
}

/// Take the last line that is `line` out of `file`, and leave every other byte as it is.
fn remove_line(file: &Path, line: &str) -> std::io::Result<()> {
    let bytes = std::fs::read(file)?;
    let mut parts: Vec<&[u8]> = bytes.split_inclusive(|&b| b == b'\n').collect();
    let found = parts.iter().rposition(|part| {
        let part = part.strip_suffix(b"\n").unwrap_or(part);
        part.strip_suffix(b"\r").unwrap_or(part) == line.as_bytes()
    });
    if let Some(at) = found {
        parts.remove(at);
        std::fs::write(file, parts.concat())?;
    }
    Ok(())
}

/// The record no longer claims `line`: a line like it that the user writes later is theirs.
fn forget_excluded(root: &Path, id: &str, line: &str) {
    let path = root.join(id).join("run.json");
    let Some(mut run) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return;
    };
    if let Some(list) = run["excluded"].as_array_mut() {
        list.retain(|l| l.as_str() != Some(line));
        let _ = write_private(&path, &run.to_string());
    }
}

/// After [`carry_out`]: with `yes`, a worktree that stayed keeps its lines.
fn drop_excluded<W: Write>(
    w: &mut W,
    root: &Path,
    repo: &Path,
    all: &[Value],
    r: &Value,
    gone: &[&str],
    yes: bool,
) {
    if yes && has_worktree(r) {
        return;
    }
    for (line, owner) in spent_excludes(repo, all, r, gone) {
        if !yes {
            let _ = writeln!(w, "  exclude   {line} in .git/info/exclude");
        } else if exclude_file(repo).is_some_and(|file| remove_line(&file, &line).is_ok()) {
            forget_excluded(root, &owner, &line);
            let _ = writeln!(w, "  exclude   {line} removed from .git/info/exclude");
        } else {
            let _ = writeln!(w, "  kept      {line} (could not edit .git/info/exclude)");
        }
    }
}

/// `only` takes those runs alone, whatever their age.
fn classify_runs(
    root: &Path,
    all: &[Value],
    only: Option<&[String]>,
    older_than_days: u64,
) -> (Vec<Plan>, Vec<Hold>) {
    let cutoff = now().saturating_sub(older_than_days.saturating_mul(86_400));
    let mut out = Vec::new();
    let mut holds = Vec::new();
    for r in all {
        let (Some(id), Some(branch)) = (r["id"].as_str(), r["branch"].as_str()) else {
            continue;
        };
        let started = r["started"].as_u64().unwrap_or(u64::MAX);
        match only {
            Some(ids) if !ids.iter().any(|x| x == id) => continue,
            None if started > cutoff => continue, // too recent to judge
            _ => {}
        }
        // A dead or interrupted process will not finish. Unknown stays until we can tell.
        if r["finished"].as_bool() != Some(true) && !is_interrupted(r) && alive(r) != Some(false) {
            if only.is_some() {
                let reason = if alive(r) == Some(true) {
                    "it is still running; see `pipishrimp relay-status`"
                } else {
                    "it cannot be shown to have stopped (no process info)"
                };
                holds.push(Hold {
                    id: id.to_string(),
                    path: r["worktree"].as_str().unwrap_or(branch).to_string(),
                    reason,
                });
            }
            continue;
        }
        if !branch.starts_with("relay/") {
            continue;
        }
        if left_running(root, r) {
            holds.push(Hold {
                id: id.to_string(),
                path: r["worktree"].as_str().unwrap_or(branch).to_string(),
                reason: STILL_RUNNING,
            });
            continue;
        }
        let wt_dir = r["worktree"].as_str().filter(|w| Path::new(w).is_dir());
        let Some(repo) = run_repo(r) else {
            if let Some(w) = wt_dir {
                holds.push(Hold {
                    id: id.to_string(),
                    path: w.to_string(),
                    reason: "its repository was not found",
                });
            }
            continue;
        };
        let repo = repo.as_path();
        // Every run, finished or not: uncommitted work (or a tree we cannot read) is the only
        // copy when the branch is still at its base. Keep the branch too, so neither half goes.
        if let Some(w) = wt_dir {
            if let Some(reason) = hold_reason(repo, Path::new(w))
                .or_else(|| worktree_is_locked(repo, Path::new(w)).then_some("locked"))
            {
                holds.push(Hold {
                    id: id.to_string(),
                    path: w.to_string(),
                    reason,
                });
                continue;
            }
        }
        if let Some(w) = r["worktree"].as_str() {
            if let Some(reason) = gone_hold_reason(repo, Path::new(w)) {
                holds.push(Hold {
                    id: id.to_string(),
                    path: w.to_string(),
                    reason,
                });
                continue;
            }
        }
        // A directory that is already gone may still be registered, which keeps its branch.
        let remove_worktree = wt_dir
            .or_else(|| {
                r["worktree"].as_str().filter(|w| {
                    let w = Path::new(w);
                    !w.exists()
                        && git_lists_worktree(repo, w) == Some(true)
                        && !worktree_is_locked(repo, w)
                })
            })
            .map(str::to_string);
        let base = r["base"].as_str().unwrap_or("");
        let delete_branch =
            branch_delete_reason(repo, base, branch).map(|why| (branch.to_string(), why));
        if remove_worktree.is_some()
            || delete_branch.is_some()
            || !spent_excludes(repo, all, r, &[]).is_empty()
        {
            out.push(Plan {
                id: id.to_string(),
                remove_worktree,
                delete_branch,
            });
        }
    }
    (out, holds)
}

pub fn plan(root: &Path, older_than_days: u64) -> Vec<Plan> {
    classify_runs(root, &runs(root), None, older_than_days).0
}

/// Checked again here: the tree can change after [`plan`]. Returns `false` when the worktree was
/// kept and nothing further for this run was carried out.
fn carry_out<W: Write>(w: &mut W, repo: &str, base: &str, plan: &Plan, yes: bool) -> bool {
    let repo_path = Path::new(repo);
    if let Some(wt) = &plan.remove_worktree {
        if !yes {
            let _ = writeln!(w, "  worktree  {wt}");
        } else if let Some(why) = hold_reason(repo_path, Path::new(wt))
            .or_else(|| gone_hold_reason(repo_path, Path::new(wt)))
            .or_else(|| worktree_is_locked(repo_path, Path::new(wt)).then_some("locked"))
        {
            let _ = writeln!(w, "  kept      {wt} ({why})");
            return false;
        } else {
            match remove_worktree_dir(repo_path, wt) {
                Ok(()) => {
                    let _ = writeln!(w, "  worktree  {wt}  removed");
                }
                Err(why) => {
                    let _ = writeln!(w, "  kept      {wt} ({why})");
                    return false;
                }
            }
        }
    }
    if let Some((b, why)) = &plan.delete_branch {
        if !yes {
            let _ = writeln!(w, "  branch    {b} ({why})");
        } else {
            let Some(now_why) = branch_delete_reason(repo_path, base, b) else {
                let _ = writeln!(w, "  kept      {b} (branch changed or cannot be checked)");
                return true;
            };
            if git_code(repo_path, &["branch", "-D", b]) == Some(0) {
                let _ = writeln!(w, "  branch    {b} ({now_why})  deleted");
            } else {
                let _ = writeln!(w, "  kept      {b} (could not delete)");
            }
        }
    }
    true
}

/// A worktree directory no run record names: a chat's worker, or a run whose record is gone.
struct Orphan {
    path: PathBuf,
    made: u64,
    repo: Option<PathBuf>,
}

/// Whether the `.git` of `wt` is a repository, or points at a directory that exists.
fn names_a_repository(wt: &Path) -> bool {
    let git = wt.join(".git");
    match std::fs::read_to_string(&git) {
        Ok(text) => text
            .strip_prefix("gitdir:")
            .is_some_and(|dir| wt.join(dir.trim()).exists()),
        Err(_) => git.is_dir(),
    }
}

/// The `pipishrimp-relay-<time>-<process>-<n>` directories in `place` that no record names and
/// whose process is not running.
fn orphans(place: &Path, all: &[Value]) -> Vec<Orphan> {
    let mut out: Vec<Orphan> = std::fs::read_dir(place)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let mut parts = name.to_str()?.strip_prefix("pipishrimp-relay-")?.split('-');
            let made: u64 = parts.next()?.parse().ok()?;
            let pid: u64 = parts.next()?.parse().ok()?;
            let path = entry.path();
            let named = all.iter().any(|r| {
                r["worktree"]
                    .as_str()
                    .is_some_and(|w| same_path(Path::new(w), &path))
            });
            let running = alive(&serde_json::json!({"pid": pid, "started": made})) == Some(true);
            if named || running || !path.is_dir() {
                return None;
            }
            // A temp directory can hold thousands of leftovers: ask git only where it can answer.
            let repo = names_a_repository(&path)
                .then(|| {
                    git_ok(
                        &path,
                        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                    )
                })
                .flatten()
                .map(|common| {
                    let common = PathBuf::from(common.trim());
                    match common.parent() {
                        Some(parent) if common.ends_with(".git") => parent.to_path_buf(),
                        _ => common,
                    }
                });
            Some(Orphan { path, made, repo })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// `path` as one word of a shell command.
fn shell_word(path: &Path) -> String {
    let text = path.to_string_lossy();
    if text
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-+:@".contains(c))
    {
        text.into_owned()
    } else {
        sh_quote(&text)
    }
}

/// How to remove `o`, by hand.
fn write_orphan_advice<W: Write>(w: &mut W, o: &Orphan) {
    // Asked first: without its `.git`, git may answer for a repository further up.
    if git_is_gone(&o.path) && only_directories(&o.path) == Some(true) {
        let _ = writeln!(
            w,
            "    (emptied by the system; delete it: rm -r {})",
            shell_word(&o.path)
        );
        return;
    }
    let _ = match &o.repo {
        Some(repo) => writeln!(
            w,
            "    git -C {} worktree remove {}",
            shell_word(repo),
            shell_word(&o.path)
        ),
        None => writeln!(w, "    (its repository was not found)"),
    };
}

/// Print the plan; with `yes` also carry it out. Returns the exit code.
pub fn run<W: Write>(w: &mut W, root: &Path, older_than_days: u64, yes: bool) -> i32 {
    // Unit tests share the temp directory: what others leave there is not theirs to see.
    let places = if cfg!(test) {
        Vec::new()
    } else {
        // Versions before 0.1.15 made their worktrees in the temp directory.
        vec![worktree_place(), std::env::temp_dir()]
    };
    run_in(w, root, &places, older_than_days, yes)
}

/// Whether `cwd` is `wt` or inside it, following symlinks when possible.
fn is_inside(cwd: &Path, wt: &Path) -> bool {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let wt = wt.canonicalize().unwrap_or_else(|_| wt.to_path_buf());
    cwd.starts_with(&wt)
}

/// Whether `branch` still exists and cannot be deleted yet, and if its changes are already in a
/// user branch. `None` when the branch is gone or can be deleted.
fn kept_branch_status(repo: &Path, r: &Value, base: &str, branch: &str) -> Option<Option<String>> {
    if branch.is_empty() {
        return None;
    }
    let full = format!("refs/heads/{branch}");
    let exists = git_ok(repo, &["rev-parse", "--verify", "-q", &full])
        .is_some_and(|rev| !rev.trim().is_empty());
    if !exists || branch_delete_reason(repo, base, branch).is_some() {
        return None;
    }
    Some(
        user_branch(repo, r, branch)
            .filter(|target| changes_already_in(repo, base, branch, target)),
    )
}

fn inside_worktree_note(
    repo: &Path,
    r: &Value,
    p: &Plan,
    cwd: Option<&Path>,
    named: Option<&Value>,
    continued: bool,
) -> Option<String> {
    let wt = p.remove_worktree.as_deref()?;
    if !cwd.is_some_and(|dir| is_inside(dir, Path::new(wt))) {
        return None;
    }
    let then = match named {
        Some(target) => {
            let same_run = target["id"] == r["id"];
            let target_base = target["base"].as_str().unwrap_or("");
            match (
                !same_run || p.delete_branch.is_none(),
                target["branch"].as_str(),
            ) {
                (true, Some(branch))
                    if matches!(
                        kept_branch_status(repo, target, target_base, branch),
                        Some(None)
                    ) =>
                {
                    format!(", then: git merge --no-edit {branch}")
                }
                _ => String::new(),
            }
        }
        None => {
            let base = r["base"].as_str().unwrap_or("");
            match (p.delete_branch.is_none(), r["branch"].as_str()) {
                (true, Some(branch))
                    if !continued
                        && matches!(kept_branch_status(repo, r, base, branch), Some(None)) =>
                {
                    format!(", then: git merge --no-edit {branch}")
                }
                _ => String::new(),
            }
        }
    };
    let checkout = if repo.ends_with(".git") {
        repo.parent().unwrap_or(repo)
    } else {
        repo
    };
    Some(format!(
        "{}: you are inside its worktree. Go to your checkout first: cd {}{then}",
        p.id,
        shell_word(checkout)
    ))
}

/// `start`'s id followed by the runs it went on from (`resumed_from`), at most `MAX_LINEAGE`
/// in total, stopping at a missing record or a loop.
fn lineage(all: &[Value], start: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut cur = Some(start);
    while let Some(r) = cur {
        if ids.len() >= MAX_LINEAGE {
            break;
        }
        let Some(id) = r["id"].as_str().filter(|s| !s.is_empty()) else {
            break;
        };
        if ids.iter().any(|seen: &String| seen == id) {
            break;
        }
        ids.push(id.to_string());
        let parent = r["resumed_from"].as_str().filter(|s| !s.is_empty());
        cur = parent.and_then(|pid| all.iter().find(|o| o["id"].as_str() == Some(pid)));
    }
    ids
}

/// `pipishrimp relay-clean <run>`: that run and the runs it went on from, looked up as `relay-log` does.
pub fn run_one<W: Write>(w: &mut W, root: &Path, which: &str, yes: bool) -> i32 {
    let all = match try_runs(root) {
        Ok(all) => all,
        Err(e) => {
            eprintln!("relay-clean: cannot read {}: {e}", root.display());
            return 2;
        }
    };
    let r = match pick_run(&all, which) {
        RunPick::One(r) => r,
        RunPick::None => {
            let _ = writeln!(w, "relay-clean: no run matches `{which}`");
            return 1;
        }
        RunPick::Many => {
            let _ = writeln!(w, "relay-clean: `{which}` matches more than one run");
            return 1;
        }
    };
    let id = r["id"].as_str().unwrap_or("?");
    let going =
        r["finished"].as_bool() != Some(true) && !is_interrupted(r) && alive(r) != Some(false);
    let refused = if left_running(root, r) {
        Some(STILL_RUNNING)
    } else if !going {
        None
    } else if alive(r) == Some(true) {
        Some("it is still running; see `pipishrimp relay-status`")
    } else {
        Some("it cannot be shown to have stopped (no process info)")
    };
    if let Some(why) = refused {
        let _ = writeln!(w, "relay-clean: {id}: {why}");
        return 1;
    }
    let ids = lineage(&all, r);
    let cwd = std::env::current_dir().ok();
    report_in(
        w,
        root,
        &all,
        Some(&ids),
        &[],
        DEFAULT_DAYS,
        yes,
        cwd.as_deref(),
    )
}

fn run_in<W: Write>(
    w: &mut W,
    root: &Path,
    places: &[PathBuf],
    older_than_days: u64,
    yes: bool,
) -> i32 {
    let cwd = std::env::current_dir().ok();
    run_in_with_cwd(w, root, places, older_than_days, yes, cwd.as_deref())
}

fn run_in_with_cwd<W: Write>(
    w: &mut W,
    root: &Path,
    places: &[PathBuf],
    older_than_days: u64,
    yes: bool,
    cwd: Option<&Path>,
) -> i32 {
    let all = match try_runs(root) {
        Ok(all) => all,
        Err(e) => {
            eprintln!("relay-clean: cannot read {}: {e}", root.display());
            return 2;
        }
    };
    report_in(w, root, &all, None, places, older_than_days, yes, cwd)
}

#[allow(clippy::too_many_arguments)]
fn report_in<W: Write>(
    w: &mut W,
    root: &Path,
    all: &[Value],
    only: Option<&[String]>,
    places: &[PathBuf],
    older_than_days: u64,
    yes: bool,
    cwd: Option<&Path>,
) -> i32 {
    let (plans, holds) = classify_runs(root, all, only, older_than_days);
    let unrecorded: Vec<Vec<Orphan>> = places
        .iter()
        .enumerate()
        .filter(|(at, place)| !places[..*at].iter().any(|p| same_path(p, place)))
        .map(|(_, place)| orphans(place, all))
        .filter(|found| !found.is_empty())
        .collect();
    if plans.is_empty() && holds.is_empty() && unrecorded.is_empty() {
        let _ = match only {
            Some(ids) => writeln!(w, "nothing to clean for {} (no worktree, and no branch that holds nothing new)", ids[0]),
            None => writeln!(w, "nothing to clean (runs older than {older_than_days} day(s) with a worktree or a branch that holds nothing new)"),
        };
        return 0;
    }
    for h in &holds {
        let _ = writeln!(w, "{}  kept {} ({})", h.id, h.path, h.reason);
    }
    // For a single run, check all plans before removing anything in its lineage.
    if let Some(ids) = only {
        let named = ids
            .first()
            .and_then(|id| all.iter().find(|r| r["id"].as_str() == Some(id.as_str())));
        let mut inside_notes = Vec::new();
        for p in &plans {
            let r: &Value = all
                .iter()
                .find(|r| r["id"] == p.id.as_str())
                .unwrap_or(&Value::Null);
            let Some(repo) = run_repo(r) else {
                continue;
            };
            if let Some(note) = inside_worktree_note(&repo, r, p, cwd, named.or(Some(r)), false) {
                inside_notes.push(note);
            }
        }
        if !inside_notes.is_empty() {
            for note in inside_notes {
                let _ = writeln!(w, "{note}");
            }
            return if yes { 1 } else { 0 };
        }
    }
    // Without `yes` nothing is removed, but the plans before this one would have been.
    let mut gone: Vec<&str> = Vec::new();
    let mut inside_ids: Vec<&str> = Vec::new();
    for p in &plans {
        let r: &Value = all
            .iter()
            .find(|r| r["id"] == p.id.as_str())
            .unwrap_or(&Value::Null);
        let Some(repo) = run_repo(r) else {
            continue;
        };
        let base = r["base"].as_str().unwrap_or("");
        // `continued_as` is silent about an accepted run.
        let has_later_round = all.iter().any(|x| x["resumed_from"] == r["id"]);
        if let Some(note) = inside_worktree_note(&repo, r, p, cwd, None, has_later_round) {
            let _ = writeln!(w, "{note}");
            inside_ids.push(&p.id);
            continue;
        }
        let _ = writeln!(w, "{}", p.id);
        // Checked again: it can have been recorded after the plan was made.
        if yes && left_running(root, r) {
            let _ = writeln!(w, "  kept      {} ({STILL_RUNNING})", p.id);
            continue;
        }
        let carried = carry_out(w, &repo.to_string_lossy(), base, p, yes);
        if carried && p.remove_worktree.is_some() && p.delete_branch.is_none() {
            if let Some(branch) = r["branch"].as_str() {
                if let Some(already_in) = kept_branch_status(&repo, r, base, branch) {
                    match (already_in, yes) {
                        (Some(target), true) => {
                            let _ = writeln!(
                                w,
                                "  branch    {branch} kept: its changes are already in {target} (to delete it: git branch -D {branch})"
                            );
                        }
                        (Some(target), false) => {
                            let _ = writeln!(
                                w,
                                "  branch    {branch} kept: its changes are already in {target}"
                            );
                        }
                        (None, true) => {
                            let _ = writeln!(
                                w,
                                "  branch    {branch} kept: it has work that is not merged (to throw it away: git branch -D {branch})"
                            );
                        }
                        (None, false) => {
                            let _ = writeln!(
                                w,
                                "  branch    {branch} kept: it has work that is not merged"
                            );
                        }
                    }
                }
            }
        }
        drop_excluded(w, root, &repo, all, r, &gone, yes);
        if !yes && p.remove_worktree.is_some() {
            gone.push(&p.id);
        }
    }
    if !unrecorded.is_empty() {
        let _ = writeln!(
            w,
            "Worktrees no run record names (relay-clean does not remove them):"
        );
        for (o, more) in unrecorded.iter().flat_map(|found| {
            let more = found.len().saturating_sub(MAX_ORPHANS);
            let shown = found.len() - more;
            found
                .iter()
                .take(shown)
                .enumerate()
                .map(move |(at, o)| (o, if at + 1 == shown { more } else { 0 }))
        }) {
            let _ = writeln!(w, "  {}  ({})", o.path.display(), ago(o.made));
            write_orphan_advice(w, o);
            if more > 0 {
                let _ = writeln!(w, "  ... and {more} more");
            }
        }
    }
    if !yes && plans.iter().any(|p| !inside_ids.contains(&p.id.as_str())) {
        let args = match only {
            Some(ids) => format!(" {}", ids[0]),
            None if older_than_days == DEFAULT_DAYS => String::new(),
            None => format!(" --days {older_than_days}"),
        };
        let _ = writeln!(
            w,
            "\nThis was a preview. Run `pipishrimp relay-clean{args} --yes` to do it. Branches that hold work you have not merged are never deleted. Worktrees with uncommitted changes are kept, and so are their branches."
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_log::RunLog;
    use pipishrimp_core::external::git;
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
    fn only_the_runs_own_registration_goes_and_a_branch_without_changes_too() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let (mine, users) = (tmp.path().join("mine"), tmp.path().join("users"));
        for (path, branch) in [(&mine, "relay/1-1-0"), (&users, "users-own")] {
            let path = path.to_str().unwrap();
            g(
                r.path(),
                &["worktree", "add", "-q", "-b", branch, path, "main"],
            );
        }
        g(&mine, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            mine.to_str().unwrap(),
            10,
        );
        // Both directories are gone, as with a disk that is not mounted.
        std::fs::remove_dir_all(&mine).unwrap();
        std::fs::remove_dir_all(&users).unwrap();
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let list = g(r.path(), &["worktree", "list", "--porcelain"]);
        assert!(list.contains("branch refs/heads/users-own"), "{list}");
        assert!(!list.contains("relay/1-1-0"), "{list}");
        let branches = g(r.path(), &["branch", "--list", "relay/*"]);
        assert!(branches.trim().is_empty(), "{branches}");
    }

    #[test]
    fn a_worktree_without_a_record_is_named_and_stays() {
        let (root, place) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let r = repo();
        // No process has this id.
        let wt = place.path().join("pipishrimp-relay-100-2147483632-0");
        let path = wt.to_str().unwrap();
        g(
            r.path(),
            &["worktree", "add", "-q", "-b", "w", path, "main"],
        );
        let mut out = Vec::new();
        run_in(
            &mut out,
            root.path(),
            &[place.path().to_path_buf()],
            3,
            true,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("does not remove them"), "{text}");
        assert!(text.contains(" worktree remove "), "{text}");
        assert!(!text.contains("nothing to clean"), "{text}");
        assert!(wt.exists());
    }

    #[test]
    fn an_emptied_worktree_is_named_once_with_how_to_delete_it() {
        let (root, place) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // No process has this id.
        let wt = place.path().join("pipishrimp-relay-100-2147483632-0");
        std::fs::create_dir_all(wt.join("src/deep")).unwrap();
        let places = [place.path().to_path_buf(), place.path().to_path_buf()];
        let mut out = Vec::new();
        run_in(&mut out, root.path(), &places, 3, true);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("emptied by the system").count(), 1, "{text}");
        assert!(text.contains("delete it: rm -r "), "{text}");
        assert!(wt.exists());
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

    fn branch_at_main(repo: &Path, branch: &str) {
        g(repo, &["branch", branch, "main"]);
    }

    #[test]
    fn uncommitted_changes_keep_the_worktree_and_the_branch_and_are_named() {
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
        // Died before the checkpoint commit. The branch is still at base; this file is the only copy.
        std::fs::write(wa.join("agent.rs"), "fn f() {}\n").unwrap();
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        assert!(
            plan(root.path(), 3).is_empty(),
            "a dirty worktree is not scheduled"
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(wa.to_str().unwrap()) && text.contains("uncommitted changes"),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(wa.join("agent.rs")).unwrap(),
            "fn f() {}\n"
        );
        assert!(
            g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"),
            "the branch stays with the worktree"
        );
    }

    #[test]
    fn ignored_build_output_does_not_keep_a_worktree() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        std::fs::write(r.path().join(".gitignore"), "build.out\n").unwrap();
        g(r.path(), &["add", "-A"]);
        g(r.path(), &["commit", "-q", "-m", "ignore"]);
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
        std::fs::write(wa.join("build.out"), "binary\n").unwrap();
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        assert!(!wa.exists(), "ignored files are not changes");
        assert!(!g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
        assert!(!String::from_utf8(out).unwrap().contains("kept"));
    }

    #[test]
    fn a_worktree_git_cannot_read_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        branch_at_main(r.path(), "relay/9-9-0");
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        std::fs::create_dir(&wa).unwrap();
        std::fs::write(wa.join("only-copy.rs"), "fn kept() {}\n").unwrap();
        record(
            root.path(),
            r.path(),
            "relay/9-9-0",
            wa.to_str().unwrap(),
            10,
        );
        assert!(plan(root.path(), 3).is_empty());
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, false);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(wa.to_str().unwrap()) && text.contains("could not read the worktree"),
            "{text}"
        );
        assert_eq!(
            std::fs::read_to_string(wa.join("only-copy.rs")).unwrap(),
            "fn kept() {}\n"
        );
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/9-9-0"));
    }

    #[test]
    fn a_worktree_the_system_emptied_is_removed_and_one_with_a_file_left_is_not() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let (empty, left) = (tmp.path().join("empty"), tmp.path().join("left"));
        for (path, branch) in [(&empty, "relay/1-1-0"), (&left, "relay/2-2-0")] {
            let at = path.to_str().unwrap();
            g(
                r.path(),
                &["worktree", "add", "-q", "-b", branch, at, "main"],
            );
            record(root.path(), r.path(), branch, at, 10);
            std::fs::remove_file(path.join(".git")).unwrap();
            std::fs::create_dir_all(path.join("src/deep")).unwrap();
        }
        std::fs::remove_file(empty.join("a")).unwrap();
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(!empty.exists(), "{text}");
        assert!(left.join("a").is_file(), "{text}");
        assert!(text.contains(".git is gone, probably removed"), "{text}");
        let branches = g(r.path(), &["branch", "--list", "relay/*"]);
        assert!(!branches.contains("relay/1-1-0"), "{branches}");
        assert!(branches.contains("relay/2-2-0"), "{branches}");
    }

    #[test]
    fn commits_only_on_a_detached_head_keep_the_worktree_and_the_branch() {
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
        g(&wa, &["checkout", "-q", "--detach"]);
        std::fs::write(wa.join("c.rs"), "fn c() {}\n").unwrap();
        g(&wa, &["add", "-A"]);
        g(&wa, &["commit", "-q", "-m", "stray"]);
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        assert!(
            plan(root.path(), 3).is_empty(),
            "the commit is not on the relay branch"
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(wa.to_str().unwrap())
                && text.contains("detached HEAD has commits not on any branch"),
            "{text}"
        );
        assert!(wa.join("c.rs").is_file());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn a_gone_worktree_with_commits_only_on_its_detached_head_is_kept() {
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
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
        g(&wa, &["checkout", "-q", "--detach"]);
        std::fs::write(wa.join("c.rs"), "fn c() {}\n").unwrap();
        g(&wa, &["add", "-A"]);
        g(&wa, &["commit", "-q", "-m", "stray"]);
        std::fs::remove_dir_all(&wa).unwrap();
        // Planned before the commit: the check before removal has to see it.
        let all = runs(root.path());
        let mut out = Vec::new();
        carry_out(
            &mut out,
            all[0]["repo"].as_str().unwrap(),
            all[0]["base"].as_str().unwrap(),
            &plans[0],
            true,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("detached HEAD has commits not on any branch"),
            "{text}"
        );
        assert!(plan(root.path(), 3).is_empty());
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("detached HEAD has commits not on any branch"),
            "{text}"
        );
        assert!(g(r.path(), &["worktree", "list", "--porcelain"]).contains("detached"));
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn a_change_after_planning_is_checked_again_before_removal() {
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
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].remove_worktree.is_some());
        assert!(plans[0].delete_branch.is_some());
        // Landed after plan() and before the delete. The second check has to see it.
        std::fs::write(wa.join("late.rs"), "fn late() {}\n").unwrap();
        let all = runs(root.path());
        let mut out = Vec::new();
        let repo = all[0]["repo"].as_str().unwrap();
        let base = all[0]["base"].as_str().unwrap();
        carry_out(&mut out, repo, base, &plans[0], true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(wa.to_str().unwrap()) && text.contains("uncommitted changes"),
            "{text}"
        );
        assert!(wa.join("late.rs").is_file());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn a_worktree_that_vanished_after_planning_does_not_keep_the_branch() {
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
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
        std::fs::remove_dir_all(&wa).unwrap();
        let all = runs(root.path());
        let mut out = Vec::new();
        carry_out(
            &mut out,
            all[0]["repo"].as_str().unwrap(),
            all[0]["base"].as_str().unwrap(),
            &plans[0],
            true,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("could not read") && !text.contains("kept"),
            "{text}"
        );
        assert!(
            !g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"),
            "the directory is gone, so the empty branch goes too"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_unfinished_run_with_uncommitted_work_is_not_cleaned() {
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
        std::fs::write(wa.join("half.rs"), "fn half() {}\n").unwrap();
        open_record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
            Some(0x7fff_fff0),
        );
        assert!(plan(root.path(), 3).is_empty());
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("uncommitted changes"), "{text}");
        assert_eq!(
            std::fs::read_to_string(wa.join("half.rs")).unwrap(),
            "fn half() {}\n"
        );
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn a_refused_worktree_remove_does_not_delete_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        branch_at_main(r.path(), "relay/1-1-0");
        // A real checkout, but not a worktree of `r`. `worktree remove` refuses it.
        // It has a tracked file, so it is not a leftover of ignored build output.
        let other = repo();
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            other.path().to_str().unwrap(),
            10,
        );
        let plans = plan(root.path(), 3);
        assert!(
            plans.iter().any(|p| p.remove_worktree.is_some()),
            "{plans:?}"
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(other.path().to_str().unwrap())
                && text.contains("git worktree remove refused"),
            "{text}"
        );
        assert!(other.path().join("a").is_file(), "the directory stays");
        assert!(
            g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"),
            "the branch stays while the directory stays"
        );
    }

    #[test]
    fn a_forgotten_directory_of_only_ignored_files_can_be_removed() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        branch_at_main(r.path(), "relay/1-1-0");
        // Not a worktree of `r`, so `git worktree remove` there refuses it. Empty tree: the
        // only file is ignored, and `.git` is a pointer rather than a private object store.
        let objects = tempfile::tempdir().unwrap();
        g(objects.path(), &["init", "-q", "-b", "main"]);
        g(objects.path(), &["config", "user.email", "t@t"]);
        g(objects.path(), &["config", "user.name", "t"]);
        g(
            objects.path(),
            &["commit", "-q", "--allow-empty", "-m", "empty"],
        );
        // `info/exclude` is not always the file a linked worktree reads. `core.excludesFile`
        // is in the shared config, so status in the worktree sees the same rule.
        let exclude = objects.path().join("exclude.list");
        std::fs::write(&exclude, "build.out\n").unwrap();
        g(
            objects.path(),
            &["config", "core.excludesFile", exclude.to_str().unwrap()],
        );
        std::fs::create_dir_all(objects.path().join(".git/info")).unwrap();
        std::fs::write(objects.path().join(".git/info/exclude"), "build.out\n").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let left = tmp.path().join("left");
        // On a branch, not detached: the empty commit is on `side`, so the stray-commit
        // rule does not apply. The directory is still not a worktree of `r`.
        g(
            objects.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                left.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(left.join("build.out"), "obj\n").unwrap();
        assert!(left.join(".git").is_file(), "worktree add did not run");
        let status = git_cmd(&left, &["status", "--porcelain", "--untracked-files=all"]);
        assert_eq!(
            hold_reason(r.path(), &left),
            None,
            "ignored build output is not a change: {status:?}"
        );
        assert_eq!(only_ignored_files(&left), Some(true), "{status:?}");
        assert_eq!(git_lists_worktree(r.path(), &left), Some(false));
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            left.to_str().unwrap(),
            10,
        );
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        assert!(
            !left.exists(),
            "only ignored files, and {} does not know this worktree: {}",
            r.path().display(),
            String::from_utf8_lossy(&out)
        );
        assert!(
            objects.path().join(".git").is_dir(),
            "the other repository stays"
        );
        assert!(!g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn huge_days_does_not_overflow_or_clean_anything() {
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
        let huge = u64::MAX / 86_400 + 1;
        assert!(plan(root.path(), huge).is_empty());
        assert!(wa.exists());
    }

    #[test]
    fn branch_checks_do_not_walk_up_or_match_substrings() {
        assert!(is_other_branch("refs/heads/main"));
        assert!(is_other_branch("refs/remotes/origin/fix/relay/x"));
        assert!(!is_other_branch("refs/heads/relay/1-1-0"));
        assert!(!is_other_branch("refs/remotes/origin/relay/1-1-0"));
        assert!(!is_other_branch("refs/tags/v1"));

        // A recorded subdirectory is resolved by `run_repo`; the checks themselves never climb.
        let parent = repo();
        let child = parent.path().join("child");
        std::fs::create_dir(&child).unwrap();
        assert!(git_ok(&child, &["rev-parse", "--git-dir"]).is_none());
    }

    #[test]
    fn carry_out_rechecks_branch_and_reports_delete_failure() {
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
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1);
        assert!(plans[0].delete_branch.is_some());
        // New commit landed on the branch after planning; worktree is clean.
        std::fs::write(wa.join("new.rs"), "fn new() {}\n").unwrap();
        g(&wa, &["add", "-A"]);
        g(&wa, &["commit", "-q", "-m", "late commit"]);
        let all = runs(root.path());
        let mut out = Vec::new();
        carry_out(
            &mut out,
            all[0]["repo"].as_str().unwrap(),
            all[0]["base"].as_str().unwrap(),
            &plans[0],
            true,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("kept") && !text.contains("deleted"), "{text}");
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));

        // Merged branch checked out in main repo: `git branch -D` fails and must not say deleted.
        let root2 = tempfile::tempdir().unwrap();
        let r2 = repo();
        g(r2.path(), &["checkout", "-q", "-b", "relay/2-2-0"]);
        record(root2.path(), r2.path(), "relay/2-2-0", "/nonexistent", 10);
        let mut out = Vec::new();
        assert_eq!(run(&mut out, root2.path(), 3, true), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("could not delete") && !text.contains("deleted"),
            "{text}"
        );
        assert!(g(r2.path(), &["branch", "--list", "relay/*"]).contains("relay/2-2-0"));
    }

    #[test]
    fn a_locked_worktree_and_its_branch_are_kept() {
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
        g(
            r.path(),
            &["worktree", "lock", "--reason", "keep", wa.to_str().unwrap()],
        );
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        assert!(plan(root.path(), 3).is_empty());
        let mut out = Vec::new();
        assert_eq!(run(&mut out, root.path(), 3, true), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(wa.to_str().unwrap()) && text.contains("(locked)"),
            "{text}"
        );
        assert!(wa.exists());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn an_interrupted_run_is_cleaned_even_when_its_pid_matches_a_live_process() {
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
                "relay/5-5-0",
                wa.to_str().unwrap(),
                "main",
            ],
        );
        open_record(
            root.path(),
            r.path(),
            "relay/5-5-0",
            wa.to_str().unwrap(),
            10,
            Some(u64::from(std::process::id())),
        );
        let p = root.path().join("relay-5-5-0/run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["interrupted"] = json!(true);
        std::fs::write(p, v.to_string()).unwrap();
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
    }

    #[test]
    fn unreadable_runs_dir_returns_error_code_2() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        std::fs::write(&file, "").unwrap();
        let mut out = Vec::new();
        assert_eq!(run(&mut out, &file, 3, false), 2);
    }

    #[test]
    fn a_run_started_from_a_directory_that_is_gone_is_still_cleaned_or_named() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let linked = tmp.path().join("linked");
        let wa = tmp.path().join("wa");
        for (branch, path) in [("feature", &linked), ("relay/1-1-0", &wa)] {
            let path = path.to_str().unwrap();
            g(
                r.path(),
                &["worktree", "add", "-q", "-b", branch, path, "main"],
            );
        }
        record(
            root.path(),
            &linked,
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        g(
            r.path(),
            &["worktree", "remove", "--force", linked.to_str().unwrap()],
        );
        let mut out = Vec::new();
        assert_eq!(run(&mut out, root.path(), 3, true), 0);
        assert!(!wa.exists(), "{}", String::from_utf8_lossy(&out));
        assert!(!g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));

        // Nothing leads to a repository any more, but the directory is still there.
        let root = tempfile::tempdir().unwrap();
        let orphan = tmp.path().join("orphan");
        std::fs::create_dir(&orphan).unwrap();
        record(
            root.path(),
            r.path(),
            "relay/2-2-0",
            orphan.to_str().unwrap(),
            10,
        );
        let dir = root.path().join("relay-2-2-0/run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&dir).unwrap()).unwrap();
        v["repo"] = json!(linked.display().to_string());
        std::fs::write(&dir, v.to_string()).unwrap();
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("its repository was not found"), "{text}");
        assert!(orphan.exists());

        // The worktree is gone too: the recorded git directory finds the branch.
        v["git_dir"] = json!(r.path().join(".git").display().to_string());
        std::fs::write(&dir, v.to_string()).unwrap();
        std::fs::remove_dir(&orphan).unwrap();
        g(r.path(), &["branch", "relay/2-2-0", "main"]);
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        assert!(
            !g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/2-2-0"),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    fn worktree_at(repo: &Path, path: &Path, branch: &str) {
        let path = path.to_str().unwrap();
        g(repo, &["worktree", "add", "-q", "-b", branch, path, "main"]);
    }

    #[test]
    fn a_repository_made_inside_the_worktree_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        worktree_at(r.path(), &wa, "relay/1-1-0");
        let inner = wa.join("inner");
        std::fs::create_dir(&inner).unwrap();
        g(&inner, &["init", "-q"]);
        g(&inner, &["config", "user.email", "t@t"]);
        g(&inner, &["config", "user.name", "t"]);
        std::fs::write(inner.join("only-copy"), "work").unwrap();
        g(&inner, &["add", "-A"]);
        g(&inner, &["commit", "-q", "-m", "inner"]);
        g(&wa, &["add", "-A"]);
        g(&wa, &["commit", "-q", "-m", "pointer"]);
        let at = wa.to_str().unwrap();
        record(root.path(), r.path(), "relay/1-1-0", at, 10);
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("nested git repository"), "{text}");
        assert!(inner.join("only-copy").is_file());
    }

    #[test]
    fn a_submodule_holds_the_worktree_only_with_work_of_its_own() {
        let lib = repo();
        g(lib.path(), &["checkout", "-q", "-b", "side"]);
        g(lib.path(), &["commit", "-q", "--allow-empty", "-m", "s"]);
        g(lib.path(), &["tag", "v1"]);
        g(lib.path(), &["checkout", "-q", "main"]);
        g(lib.path(), &["branch", "-q", "-D", "side"]);
        let r = repo();
        let from = lib.path().to_string_lossy().into_owned();
        let file = "protocol.file.allow=always";
        g(
            r.path(),
            &["-c", file, "submodule", "add", "-q", &from, "lib"],
        );
        g(
            r.path(),
            &["config", "-f", ".gitmodules", "submodule.lib.ignore", "all"],
        );
        g(r.path(), &["add", ".gitmodules"]);
        g(r.path(), &["commit", "-q", "-m", "lib"]);
        let place = tempfile::tempdir().unwrap();
        let wt = place.path().join("wt");
        worktree_at(r.path(), &wt, "relay/1");
        g(&wt, &["-c", file, "submodule", "update", "-q", "--init"]);
        let sub = wt.join("lib");
        assert!(sub.join("a").is_file());
        assert!(g(&sub, &["tag"]).contains("v1"));
        // The clone has upstream's tag, which is on no branch there.
        assert_eq!(hold_reason(r.path(), &wt), None);
        // Hidden from a plain `git status` by `ignore = all`.
        std::fs::write(sub.join("new"), "work").unwrap();
        assert_eq!(hold_reason(r.path(), &wt), Some("uncommitted changes"));
        // Committed there and on the branch: only the submodule's own commit is left to see.
        for dir in [&sub, &wt] {
            g(dir, &["config", "user.email", "t@t"]);
            g(dir, &["config", "user.name", "t"]);
        }
        g(&sub, &["add", "new"]);
        g(&sub, &["commit", "-q", "-m", "mine"]);
        g(&sub, &["tag", "v2"]);
        g(&wt, &["add", "-f", "lib"]);
        g(&wt, &["commit", "-q", "-m", "pointer"]);
        assert_eq!(
            hold_reason(r.path(), &wt),
            Some("has a submodule with commits that are on no remote")
        );
    }

    #[test]
    fn a_run_started_in_a_subdirectory_is_cleaned() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let sub = r.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        worktree_at(r.path(), &wa, "relay/1-1-0");
        // `record` asks for `main`, which works from a subdirectory too.
        let at = wa.to_str().unwrap();
        record(root.path(), &sub, "relay/1-1-0", at, 10);
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        assert!(!wa.exists(), "{}", String::from_utf8_lossy(&out));
        assert!(!g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[cfg(unix)]
    #[test]
    fn a_check_left_running_keeps_the_worktree_and_the_branch() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        worktree_at(r.path(), &wa, "relay/1-1-0");
        let at = wa.to_str().unwrap();
        open_record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            at,
            10,
            Some(0x7fff_fff0),
        );
        let plans = plan(root.path(), 3);
        assert_eq!(plans.len(), 1, "{plans:?}");
        let mut child = Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        let start = crate::relay_log::process_start(child.id()).unwrap().1;
        std::fs::write(
            root.path().join("relay-1-1-0/checking.json"),
            json!({"pgid": child.id(), "pgid_start": start}).to_string(),
        )
        .unwrap();
        let mut out = Vec::new();
        run(&mut out, root.path(), 3, true);
        let _ = child.kill();
        let _ = child.wait();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("still running") && text.contains("relay-status"),
            "{text}"
        );
        assert!(wa.exists());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/1-1-0"));
    }

    #[test]
    fn the_preview_repeats_the_days_it_was_given() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        branch_at_main(r.path(), "relay/1-1-0");
        record(root.path(), r.path(), "relay/1-1-0", "/nonexistent", 10);
        let mut out = Vec::new();
        run(&mut out, root.path(), 0, false);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("relay-clean --days 0 --yes"), "{text}");
    }

    fn patch(root: &Path, id: &str, key: &str, value: Value) {
        let p = root.join(id).join("run.json");
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v[key] = value;
        std::fs::write(p, v.to_string()).unwrap();
    }

    #[test]
    fn a_named_run_is_taken_whatever_its_age_and_a_running_one_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let (wa, wb) = (tmp.path().join("wa"), tmp.path().join("wb"));
        for (wt, branch) in [(&wa, "relay/1-1-0"), (&wb, "relay/2-2-0")] {
            worktree_at(r.path(), wt, branch);
            record(root.path(), r.path(), branch, wt.to_str().unwrap(), 0);
        }
        let mut out = Vec::new();
        assert_eq!(run_one(&mut out, root.path(), "relay/1-1-0", false), 0);
        let text = String::from_utf8(out).unwrap();
        let last = text.trim_end().lines().last().unwrap();
        assert!(
            last.contains("`pipishrimp relay-clean relay-1-1-0 --yes`"),
            "{text}"
        );
        assert!(wa.exists() && !text.contains("relay-2-2-0"), "{text}");
        assert_eq!(
            run_one(&mut Vec::new(), root.path(), "relay-1-1-0", true),
            0
        );
        assert!(!wa.exists() && wb.exists());

        patch(root.path(), "relay-2-2-0", "finished", json!(false));
        let mut out = Vec::new();
        assert_eq!(run_one(&mut out, root.path(), "relay-2-2-0", true), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("still running") && wb.exists(), "{text}");
    }

    #[test]
    fn a_detached_head_on_the_branch_tip_does_not_make_it_merged() {
        let r = repo();
        let base = g(r.path(), &["rev-parse", "main"]).trim().to_string();
        g(r.path(), &["checkout", "-q", "-b", "relay/1-1-0"]);
        std::fs::write(r.path().join("b"), "work").unwrap();
        g(r.path(), &["add", "-A"]);
        g(r.path(), &["commit", "-q", "-m", "agent work"]);
        g(r.path(), &["checkout", "-q", "--detach"]);
        assert_eq!(branch_delete_reason(r.path(), &base, "relay/1-1-0"), None);
        g(r.path(), &["branch", "mine"]);
        assert_eq!(
            branch_delete_reason(r.path(), &base, "relay/1-1-0"),
            Some("already merged")
        );
    }

    #[test]
    fn an_excluded_line_goes_with_the_last_worktree_that_needs_it() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let (wa, wb) = (tmp.path().join("wa"), tmp.path().join("wb"));
        for (wt, branch) in [(&wa, "relay/1-1-0"), (&wb, "relay/2-2-0")] {
            worktree_at(r.path(), wt, branch);
            record(root.path(), r.path(), branch, wt.to_str().unwrap(), 10);
            let id = branch.replace('/', "-");
            patch(root.path(), &id, "link", json!(["deps"]));
        }
        patch(root.path(), "relay-1-1-0", "excluded", json!(["/deps"]));
        let exclude = r.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "# mine\r\n/deps\nlast").unwrap();

        assert_eq!(
            run_one(&mut Vec::new(), root.path(), "relay-1-1-0", true),
            0
        );
        assert_eq!(std::fs::read(&exclude).unwrap(), b"# mine\r\n/deps\nlast");
        let mut out = Vec::new();
        assert_eq!(run_one(&mut out, root.path(), "relay-2-2-0", true), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("/deps removed from"), "{text}");
        assert_eq!(std::fs::read(&exclude).unwrap(), b"# mine\r\nlast");
    }

    #[test]
    fn the_preview_names_an_excluded_line_that_two_removed_worktrees_shared() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        for (wt, branch) in [("wa", "relay/1-1-0"), ("wb", "relay/2-2-0")] {
            let wt = tmp.path().join(wt);
            worktree_at(r.path(), &wt, branch);
            record(root.path(), r.path(), branch, wt.to_str().unwrap(), 10);
            patch(
                root.path(),
                &branch.replace('/', "-"),
                "link",
                json!(["deps"]),
            );
        }
        patch(root.path(), "relay-1-1-0", "excluded", json!(["/deps"]));
        let exclude = r.path().join(".git/info/exclude");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&exclude, "/deps\n").unwrap();

        for (yes, line) in [
            (false, "exclude   /deps in .git/info/exclude"),
            (true, "exclude   /deps removed from .git/info/exclude"),
        ] {
            let mut out = Vec::new();
            assert_eq!(run_in(&mut out, root.path(), &[], 1, yes), 0);
            let text = String::from_utf8(out).unwrap();
            assert_eq!(text.matches(line).count(), 1, "{text}");
        }
        assert_eq!(std::fs::read(&exclude).unwrap(), b"");
    }

    #[test]
    fn changes_a_continuation_committed_do_not_keep_the_old_worktree() {
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("new"));
        worktree_at(r.path(), &old, "relay/1-1-0");
        worktree_at(r.path(), &new, "relay/2-2-0");
        for wt in [&old, &new] {
            std::fs::remove_file(wt.join("a")).unwrap();
            std::fs::write(wt.join("half.rs"), "fn half() {}\n").unwrap();
        }
        g(&new, &["add", "-A"]);
        let subject = "relay resume: uncommitted changes from relay-1-1-0";
        g(&new, &["commit", "-q", "-m", subject]);
        assert_eq!(hold_reason(r.path(), &old), None);
        std::fs::write(old.join("half.rs"), "fn more() {}\n").unwrap();
        assert_eq!(hold_reason(r.path(), &old), Some("uncommitted changes"));
    }

    #[test]
    fn a_long_list_of_worktrees_without_a_record_is_cut_short() {
        let (root, place) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for n in 0..MAX_ORPHANS + 3 {
            // No process has this id.
            let name = format!("pipishrimp-relay-100-2147483632-{n}");
            std::fs::create_dir(place.path().join(name)).unwrap();
        }
        let mut out = Vec::new();
        run_in(
            &mut out,
            root.path(),
            &[place.path().to_path_buf()],
            3,
            false,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("emptied by the system").count(), MAX_ORPHANS);
        assert!(text.contains("... and 3 more"), "{text}");
    }

    #[test]
    fn lineage_stops_at_missing_parent_loop_and_cap() {
        let mk = |id: &str, from: Option<&str>| match from {
            Some(p) => json!({ "id": id, "resumed_from": p }),
            None => json!({ "id": id }),
        };
        let chain = vec![
            mk("c", Some("b")),
            mk("b", Some("a")),
            mk("a", Some("missing")),
        ];
        assert_eq!(lineage(&chain, &chain[0]), vec!["c", "b", "a"]);

        let looped = vec![mk("b", Some("a")), mk("a", Some("b"))];
        assert_eq!(lineage(&looped, &looped[0]), vec!["b", "a"]);

        let long: Vec<Value> = (0..25)
            .map(|i| {
                mk(
                    &format!("r{i}"),
                    (i > 0).then(|| format!("r{}", i - 1)).as_deref(),
                )
            })
            .collect();
        let got = lineage(&long, long.last().unwrap());
        assert_eq!(got.len(), MAX_LINEAGE);
        assert_eq!(got[0], "r24");
        assert_eq!(got[MAX_LINEAGE - 1], "r5");
    }

    #[test]
    fn unmerged_branch_is_named_as_kept_in_preview_and_yes() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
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
        let preview_expected = "  branch    relay/2-2-0 kept: it has work that is not merged";
        let yes_expected =
            "  branch    relay/2-2-0 kept: it has work that is not merged (to throw it away: git branch -D relay/2-2-0)";

        let mut preview = Vec::new();
        assert_eq!(run(&mut preview, root.path(), 3, false), 0);
        let preview_text = String::from_utf8(preview).unwrap();
        assert!(preview_text.contains(preview_expected), "{preview_text}");
        assert!(!preview_text.contains("git branch -D"), "{preview_text}");
        assert!(wb.exists());

        let mut cleaned = Vec::new();
        assert_eq!(run(&mut cleaned, root.path(), 3, true), 0);
        let cleaned_text = String::from_utf8(cleaned).unwrap();
        assert!(cleaned_text.contains(yes_expected), "{cleaned_text}");
        assert!(!wb.exists());
        assert!(g(r.path(), &["branch", "--list", "relay/*"]).contains("relay/2-2-0"));
    }

    #[test]
    fn squash_merged_branch_reports_changes_already_in_main() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wb = tmp.path().join("wb");
        let base = g(r.path(), &["rev-parse", "main"]).trim().to_string();
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/3-3-0",
                wb.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(wb.join("b"), "work").unwrap();
        g(&wb, &["add", "-A"]);
        g(&wb, &["commit", "-q", "-m", "agent work"]);

        // Squash-merge into main and add another unrelated commit.
        g(r.path(), &["merge", "--squash", "relay/3-3-0"]);
        g(r.path(), &["commit", "-q", "-m", "squash"]);
        std::fs::write(r.path().join("c"), "other").unwrap();
        g(r.path(), &["add", "c"]);
        g(r.path(), &["commit", "-q", "-m", "other"]);

        record(
            root.path(),
            r.path(),
            "relay/3-3-0",
            wb.to_str().unwrap(),
            10,
        );
        patch(root.path(), "relay-3-3-0", "started_on", json!("main"));
        patch(root.path(), "relay-3-3-0", "base", json!(base));

        let mut preview = Vec::new();
        assert_eq!(run(&mut preview, root.path(), 3, false), 0);
        let preview_text = String::from_utf8(preview).unwrap();
        assert!(
            preview_text.contains("  branch    relay/3-3-0 kept: its changes are already in main"),
            "{preview_text}"
        );
        assert!(!preview_text.contains("git branch -D"), "{preview_text}");
        assert!(wb.exists());

        let mut cleaned = Vec::new();
        assert_eq!(run(&mut cleaned, root.path(), 3, true), 0);
        let cleaned_text = String::from_utf8(cleaned).unwrap();
        assert!(
            cleaned_text.contains(
                "  branch    relay/3-3-0 kept: its changes are already in main (to delete it: git branch -D relay/3-3-0)"
            ),
            "{cleaned_text}"
        );
        assert!(!wb.exists());
    }

    #[test]
    fn clean_refuses_when_inside_worktree_and_days_skips_it() {
        let root = tempfile::tempdir().unwrap();
        let r = repo();
        let tmp = tempfile::tempdir().unwrap();
        let wa = tmp.path().join("wa");
        let wb = tmp.path().join("wb");
        let wc = tmp.path().join("wc");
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
        std::fs::write(wa.join("new.txt"), "unmerged").unwrap();
        g(&wa, &["add", "-A"]);
        g(&wa, &["commit", "-q", "-m", "work"]);
        record(
            root.path(),
            r.path(),
            "relay/1-1-0",
            wa.to_str().unwrap(),
            10,
        );
        // Empty branch (nothing left to merge).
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
        record(
            root.path(),
            r.path(),
            "relay/2-2-0",
            wb.to_str().unwrap(),
            10,
        );
        // Another old worktree outside cwd that --days should still clean.
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/3-3-0",
                wc.to_str().unwrap(),
                "main",
            ],
        );
        record(
            root.path(),
            r.path(),
            "relay/3-3-0",
            wc.to_str().unwrap(),
            10,
        );

        let all = runs(root.path());
        let checkout = shell_word(&top_level(r.path().to_path_buf()));
        let sub = wa.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let expected_unmerged = format!(
            "relay-1-1-0: you are inside its worktree. Go to your checkout first: cd {checkout}, then: git merge --no-edit relay/1-1-0"
        );

        let mut preview = Vec::new();
        let pcode = report_in(
            &mut preview,
            root.path(),
            &all,
            Some(&["relay-1-1-0".to_string()]),
            &[],
            DEFAULT_DAYS,
            false,
            Some(&sub),
        );
        assert_eq!(pcode, 0);
        let ptext = String::from_utf8(preview).unwrap();
        assert!(ptext.contains(&expected_unmerged), "{ptext}");
        assert!(!ptext.contains("This was a preview"), "{ptext}");

        let mut refused = Vec::new();
        let rcode = report_in(
            &mut refused,
            root.path(),
            &all,
            Some(&["relay-1-1-0".to_string()]),
            &[],
            DEFAULT_DAYS,
            true,
            Some(&sub),
        );
        assert_eq!(rcode, 1);
        let rtext = String::from_utf8(refused).unwrap();
        assert!(rtext.contains(&expected_unmerged), "{rtext}");
        assert!(wa.exists());

        // Merged / empty branch omits `, then: git merge --no-edit ...`.
        let mut empty_refused = Vec::new();
        let ecode = report_in(
            &mut empty_refused,
            root.path(),
            &all,
            Some(&["relay-2-2-0".to_string()]),
            &[],
            DEFAULT_DAYS,
            true,
            Some(&wb),
        );
        assert_eq!(ecode, 1);
        let etext = String::from_utf8(empty_refused).unwrap();
        let expected_empty = format!(
            "relay-2-2-0: you are inside its worktree. Go to your checkout first: cd {checkout}"
        );
        assert!(etext.contains(&expected_empty), "{etext}");
        assert!(!etext.contains("git merge"), "{etext}");
        assert!(wb.exists());

        // `--days` skips the worktree cwd is inside with that line and cleans the other ones.
        let mut days_out = Vec::new();
        let dcode = run_in_with_cwd(&mut days_out, root.path(), &[], 3, true, Some(&sub));
        assert_eq!(dcode, 0);
        let dtext = String::from_utf8(days_out).unwrap();
        assert!(dtext.contains(&expected_unmerged), "{dtext}");
        assert!(wa.exists());
        assert!(!wb.exists() && !wc.exists());
    }

    #[test]
    fn inside_worktree_note_uses_named_branch_and_omits_then_when_continued() {
        let r = tempfile::tempdir().unwrap();
        let wt_parent = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        g(r.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(r.path().join("f.txt"), "base\n").unwrap();
        g(r.path(), &["add", "f.txt"]);
        g(r.path(), &["commit", "-q", "-m", "base"]);

        let w1 = wt_parent.path().join("w1");
        let w2 = wt_parent.path().join("w2");
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/1-0-0",
                w1.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(w1.join("a.txt"), "round1\n").unwrap();
        g(&w1, &["add", "a.txt"]);
        g(&w1, &["commit", "-q", "-m", "round1"]);
        g(
            r.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "relay/2-0-0",
                w2.to_str().unwrap(),
                "relay/1-0-0",
            ],
        );
        std::fs::write(w2.join("b.txt"), "round2\n").unwrap();
        g(&w2, &["add", "b.txt"]);
        g(&w2, &["commit", "-q", "-m", "round2"]);

        let base = String::from_utf8(
            Command::new("git")
                .current_dir(r.path())
                .args(["rev-parse", "main"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let old = now().saturating_sub(10 * 86_400);
        let r1 = serde_json::json!({
            "id": "relay-1-0-0",
            "repo": r.path().display().to_string(),
            "base": base,
            "branch": "relay/1-0-0",
            "worktree": w1.display().to_string(),
            "finished": true,
            "accepted": false,
            "started": old,
        });
        let r2 = serde_json::json!({
            "id": "relay-2-0-0",
            "resumed_from": "relay-1-0-0",
            "repo": r.path().display().to_string(),
            "base": base,
            "branch": "relay/2-0-0",
            "worktree": w2.display().to_string(),
            "finished": true,
            "accepted": false,
            "started": old + 1,
        });
        std::fs::create_dir_all(root.path().join("relay-1-0-0")).unwrap();
        std::fs::create_dir_all(root.path().join("relay-2-0-0")).unwrap();
        std::fs::write(
            root.path().join("relay-1-0-0/run.json"),
            serde_json::to_vec(&r1).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.path().join("relay-2-0-0/run.json"),
            serde_json::to_vec(&r2).unwrap(),
        )
        .unwrap();

        let all = runs(root.path());
        let checkout = shell_word(&top_level(r.path().to_path_buf()));

        // `relay-clean relay-2-0-0` while inside `relay-1-0-0`'s worktree names `relay/2-0-0`.
        let mut named_out = Vec::new();
        let ncode = report_in(
            &mut named_out,
            root.path(),
            &all,
            Some(&["relay-2-0-0".to_string(), "relay-1-0-0".to_string()]),
            &[],
            DEFAULT_DAYS,
            false,
            Some(&w1),
        );
        assert_eq!(ncode, 0);
        let ntext = String::from_utf8(named_out).unwrap();
        assert!(
            ntext.contains(&format!(
                "relay-1-0-0: you are inside its worktree. Go to your checkout first: cd {checkout}, then: git merge --no-edit relay/2-0-0"
            )),
            "{ntext}"
        );
        assert!(
            !ntext.contains("git merge --no-edit relay/1-0-0"),
            "{ntext}"
        );

        // `--days` while inside `relay-1-0-0`'s worktree omits `, then:` because `relay-2-0-0`
        // continues it.
        let mut days_out = Vec::new();
        let dcode = run_in_with_cwd(&mut days_out, root.path(), &[], 3, false, Some(&w1));
        assert_eq!(dcode, 0);
        let dtext = String::from_utf8(days_out).unwrap();
        let line = dtext
            .lines()
            .find(|l| l.starts_with("relay-1-0-0: you are inside its worktree."))
            .unwrap_or_else(|| panic!("{dtext}"));
        assert_eq!(
            line,
            format!(
                "relay-1-0-0: you are inside its worktree. Go to your checkout first: cd {checkout}"
            )
        );
    }
}
