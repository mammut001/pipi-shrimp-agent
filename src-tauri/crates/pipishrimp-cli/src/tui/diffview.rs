//! `/diff`: what changed in the working folder, from git, without leaving the chat.
//! `/diff` lists changed files with their line counts; `/diff <path>` and `/diff all` show the
//! diff itself (capped). Untracked files count as added.

use std::path::Path;
use std::process::{Command, Stdio};

/// Most diff lines shown in the transcript.
pub const MAX_LINES: usize = 400;

pub enum DiffView {
    /// Shown as a notice (summary, or why nothing can be shown).
    Text(String),
    /// A unified diff, rendered with colours.
    Patch(String),
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        // Non-ASCII file names as they are, not as quoted octal escapes.
        .args(["-c", "core.quotePath=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    // `git diff --no-index` exits 1 when the files differ.
    (out.status.success() || out.status.code() == Some(1))
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Untracked files below `dir`, relative to it (NUL-separated, so odd names are not quoted).
fn untracked(dir: &Path) -> Vec<String> {
    git(dir, &["ls-files", "-z", "--others", "--exclude-standard"])
        .unwrap_or_default()
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Lines of a new file: regular text files up to 8 MB only (anything else is just "new").
fn new_file_lines(path: &Path) -> Option<usize> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    Some(
        bytes.iter().filter(|&&c| c == b'\n').count()
            + usize::from(bytes.last().is_some_and(|&c| c != b'\n')),
    )
}

pub fn view(dir: &Path, arg: Option<&str>) -> DiffView {
    if git(dir, &["rev-parse", "--is-inside-work-tree"]).is_none() {
        return DiffView::Text(format!(
            "/diff: {} is not in a git repository",
            dir.display()
        ));
    }
    let has_head =
        git(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_some_and(|s| !s.is_empty());
    // Without a commit yet, compare with the empty tree: staged files then show up too.
    let base = if has_head {
        "HEAD".to_string()
    } else {
        git(dir, &["hash-object", "-t", "tree", "/dev/null"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "4b825dc642cb6eb9a060e54bf8d69288fbee4904".into())
    };
    let base = [base.as_str()];
    match arg.map(str::trim).filter(|a| !a.is_empty()) {
        None => summary(dir, &base),
        Some("all") => patch(dir, &base, None),
        Some(path) => patch(dir, &base, Some(path)),
    }
}

fn summary(dir: &Path, base: &[&str]) -> DiffView {
    // `--relative`: paths relative to the folder, like the untracked list and `/diff <path>`.
    let mut args = vec!["diff", "--numstat", "--relative"];
    args.extend_from_slice(base);
    let numstat = git(dir, &args).unwrap_or_default();
    let mut rows: Vec<(String, String)> = numstat
        .lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            let (a, d, f) = (it.next()?, it.next()?, it.next()?);
            let counts = if a == "-" {
                "binary".to_string()
            } else {
                format!("+{a} -{d}")
            };
            Some((f.to_string(), counts))
        })
        .collect();
    for f in untracked(dir) {
        let n = new_file_lines(&dir.join(&f));
        rows.push((
            f,
            n.map(|n| format!("+{n} (new)"))
                .unwrap_or_else(|| "new".into()),
        ));
    }
    if rows.is_empty() {
        return DiffView::Text("/diff: no changes since the last commit".into());
    }
    let w = rows
        .iter()
        .map(|(f, _)| f.chars().count())
        .max()
        .unwrap_or(0)
        .min(60);
    let mut text = format!(
        "{} changed file{} since the last commit (/diff <path> or /diff all shows the changes):",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" }
    );
    for (f, c) in rows.iter().take(50) {
        text.push_str(&format!("\n  {f:<w$}  {c}"));
    }
    if rows.len() > 50 {
        text.push_str(&format!("\n  ... and {} more", rows.len() - 50));
    }
    DiffView::Text(text)
}

fn patch(dir: &Path, base: &[&str], path: Option<&str>) -> DiffView {
    let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--relative"];
    args.extend_from_slice(base);
    if let Some(p) = path {
        args.extend(["--", p]);
    }
    let mut text = git(dir, &args).unwrap_or_default();
    // Untracked text files: shown as new files, until the cap is reached.
    for f in untracked(dir).into_iter().filter(|f| {
        path.is_none_or(|p| f == p || f.starts_with(&format!("{}/", p.trim_end_matches('/'))))
    }) {
        if text.lines().count() > MAX_LINES {
            break;
        }
        if new_file_lines(&dir.join(&f)).is_none() {
            text.push_str(&format!("new file {f} (binary or large, not shown)\n"));
            continue;
        }
        if let Some(d) = git(
            dir,
            &["diff", "--no-color", "--no-index", "--", "/dev/null", &f],
        ) {
            text.push_str(&d);
        }
    }
    if text.trim().is_empty() {
        return DiffView::Text(match path {
            Some(p) => format!("/diff: no changes in {p}"),
            None => "/diff: no changes since the last commit".into(),
        });
    }
    let total = text.lines().count();
    if total > MAX_LINES {
        let mut cut: String = text.lines().take(MAX_LINES).collect::<Vec<_>>().join("\n");
        cut.push_str(&format!(
            "\n... {} more lines (narrow it: /diff <path>)",
            total - MAX_LINES
        ));
        text = cut;
    }
    DiffView::Patch(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let g = |args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap()
                .status
                .success());
        };
        g(&["init", "-q"]);
        std::fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
        g(&["add", "."]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
        d
    }

    #[test]
    fn summary_lists_changed_and_new_files() {
        let d = repo();
        std::fs::write(d.path().join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "new\nfile\n").unwrap();
        match view(d.path(), None) {
            DiffView::Text(t) => {
                assert!(t.starts_with("2 changed files"), "{t}");
                assert!(t.contains("a.txt  +2 -1"), "{t}");
                assert!(t.contains("b.txt  +2 (new)"), "{t}");
            }
            DiffView::Patch(p) => panic!("{p}"),
        }
    }

    #[test]
    fn a_path_shows_its_patch_and_new_files_count() {
        let d = repo();
        std::fs::write(d.path().join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "new\n").unwrap();
        match view(d.path(), Some("a.txt")) {
            DiffView::Patch(p) => {
                assert!(p.contains("-two\n+TWO"), "{p}");
                assert!(!p.contains("b.txt"), "{p}");
            }
            DiffView::Text(t) => panic!("{t}"),
        }
        match view(d.path(), Some("all")) {
            DiffView::Patch(p) => assert!(p.contains("+new") && p.contains("b.txt"), "{p}"),
            DiffView::Text(t) => panic!("{t}"),
        }
    }

    #[test]
    fn tracked_non_ascii_names_are_not_quoted() {
        let d = repo();
        std::fs::write(d.path().join("你好.md"), "1\n").unwrap();
        let g = |args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap()
                .status
                .success());
        };
        g(&["add", "."]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "cjk",
        ]);
        std::fs::write(d.path().join("你好.md"), "2\n").unwrap();
        match view(d.path(), None) {
            DiffView::Text(t) => assert!(t.contains("\n  你好.md  +1 -1"), "{t}"),
            DiffView::Patch(p) => panic!("{p}"),
        }
        assert!(
            matches!(view(d.path(), Some("你好.md")), DiffView::Patch(p) if p.contains("b/你好.md"))
        );
    }

    #[test]
    fn clean_tree_and_no_repo() {
        let d = repo();
        assert!(matches!(view(d.path(), None), DiffView::Text(t) if t.contains("no changes")));
        let plain = tempfile::tempdir().unwrap();
        assert!(
            matches!(view(plain.path(), None), DiffView::Text(t) if t.contains("not in a git repository"))
        );
    }

    #[test]
    fn long_patches_are_capped() {
        let d = repo();
        let big: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(d.path().join("a.txt"), big).unwrap();
        match view(d.path(), Some("a.txt")) {
            DiffView::Patch(p) => {
                assert_eq!(p.lines().count(), MAX_LINES + 1);
                assert!(
                    p.ends_with("(narrow it: /diff <path>)"),
                    "{}",
                    &p[p.len() - 80..]
                );
            }
            DiffView::Text(t) => panic!("{t}"),
        }
    }

    #[test]
    fn no_commit_yet_shows_staged_files_and_odd_names_survive() {
        let d = tempfile::tempdir().unwrap();
        let g = |args: &[&str]| {
            assert!(Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap()
                .status
                .success());
        };
        g(&["init", "-q"]);
        std::fs::write(d.path().join("staged.txt"), "a\n").unwrap();
        g(&["add", "staged.txt"]);
        std::fs::write(d.path().join("café.txt"), "b\n").unwrap();
        match view(d.path(), None) {
            DiffView::Text(t) => {
                assert!(t.contains("staged.txt  +1 -0"), "{t}");
                assert!(t.contains("café.txt    +1 (new)"), "{t}");
            }
            DiffView::Patch(p) => panic!("{p}"),
        }
    }

    #[test]
    fn from_a_subfolder_paths_are_relative_to_it() {
        let d = repo();
        std::fs::create_dir_all(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/x.txt"), "1\n").unwrap();
        let g = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap()
        };
        g(&["add", "sub/x.txt"]);
        g(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "x",
        ]);
        std::fs::write(d.path().join("sub/x.txt"), "2\n").unwrap();
        let sub = d.path().join("sub");
        match view(&sub, None) {
            DiffView::Text(t) => assert!(t.contains("\n  x.txt  +1 -1"), "{t}"),
            DiffView::Patch(p) => panic!("{p}"),
        }
        assert!(matches!(view(&sub, Some("x.txt")), DiffView::Patch(p) if p.contains("+2")));
    }
}
