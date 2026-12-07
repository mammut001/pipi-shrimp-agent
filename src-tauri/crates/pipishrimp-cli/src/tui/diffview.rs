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

fn untracked(dir: &Path) -> Vec<String> {
    git(dir, &["ls-files", "--others", "--exclude-standard"])
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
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
    let base: &[&str] = if has_head { &["HEAD"] } else { &[] };
    match arg.map(str::trim).filter(|a| !a.is_empty()) {
        None => summary(dir, base),
        Some("all") => patch(dir, base, None),
        Some(path) => patch(dir, base, Some(path)),
    }
}

fn summary(dir: &Path, base: &[&str]) -> DiffView {
    let mut args = vec!["diff", "--numstat"];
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
        let n = std::fs::read_to_string(dir.join(&f))
            .map(|t| t.lines().count())
            .ok();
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
    let mut args = vec!["diff", "--no-color", "--no-ext-diff"];
    args.extend_from_slice(base);
    if let Some(p) = path {
        args.extend(["--", p]);
    }
    let mut text = git(dir, &args).unwrap_or_default();
    // Untracked files: shown as new files.
    for f in untracked(dir).into_iter().filter(|f| {
        path.is_none_or(|p| f == p || f.starts_with(&format!("{}/", p.trim_end_matches('/'))))
    }) {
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
}
