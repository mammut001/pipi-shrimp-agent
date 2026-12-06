//! The working folder in the TUI: path resolution for `/cd`, the footer text and the home hint.
//!
//! Everything here is pure (the caller passes `home` and the base folder), so it is tested with
//! temp dirs and never touches the real home.

use std::path::{Component, Path, PathBuf};
use unicode_width::UnicodeWidthChar;

/// Shown once at startup, only when the working folder is exactly the home folder.
pub const HOME_HINT: &str = "You are in your home folder. /cd <folder> to work somewhere else, /cd --new <name> to start a new project.";

/// What `/cd` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdRequest {
    pub path: String,
    /// `--new`: create the folder (mkdir -p) first.
    pub create: bool,
}

/// The user's home folder (`HOME`, or `USERPROFILE` on Windows).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Parse the argument text after `/cd`. `None` = missing argument (usage).
pub fn parse_cd_args(args: &str) -> Option<CdRequest> {
    let args = args.trim();
    let (create, rest) = match args.strip_prefix("--new") {
        Some(r) if r.is_empty() || r.starts_with(char::is_whitespace) => (true, r.trim()),
        _ => (false, args),
    };
    let rest = unquote(rest);
    (!rest.is_empty()).then(|| CdRequest {
        path: rest.to_string(),
        create,
    })
}

fn unquote(s: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner.trim();
        }
    }
    s
}

/// Lexically join `arg` onto `base`: `~` and `~/x` use `home`, absolute paths stand alone,
/// anything else is relative to `base`. `.` and `..` are resolved by the caller via canonicalize.
fn join(arg: &str, base: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    if arg == "~" || arg.starts_with("~/") || arg.starts_with("~\\") {
        let h = home.ok_or("cannot expand ~: the home folder is unknown")?;
        return Ok(h.join(arg[1..].trim_start_matches(['/', '\\'])));
    }
    let p = Path::new(arg);
    Ok(if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    })
}

/// `/cd <path>`: an existing directory, canonicalized (symlinks resolved, like a fresh start).
pub fn resolve_existing(arg: &str, base: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let p = join(arg, base, home)?;
    let shown = display_path(&p, home);
    match std::fs::metadata(&p) {
        Ok(m) if m.is_dir() => p
            .canonicalize()
            .map_err(|e| format!("cannot open {shown}: {e}")),
        Ok(_) => Err(format!("{shown} is not a folder")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "no such folder: {shown} (/cd --new {arg} creates it)"
        )),
        Err(e) => Err(format!("cannot open {shown}: {e}")),
    }
}

/// `/cd --new <name-or-path>`: create the folder (mkdir -p) and return it canonicalized.
/// An existing folder is fine (nothing is overwritten); an existing file is an error.
pub fn resolve_new(arg: &str, base: &Path, home: Option<&Path>) -> Result<(PathBuf, bool), String> {
    let p = join(arg, base, home)?;
    let shown = display_path(&p, home);
    if p.components().any(|c| c == Component::ParentDir) {
        // `a/../b` would create `a` first and then be ambiguous about what was asked for.
        return Err(format!("{shown}: use a path without `..` for a new folder"));
    }
    let existed = match std::fs::metadata(&p) {
        Ok(m) if m.is_dir() => true,
        Ok(_) => return Err(format!("{shown} exists and is not a folder")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("cannot use {shown}: {e}")),
    };
    if !existed {
        std::fs::create_dir_all(&p).map_err(|e| format!("cannot create {shown}: {e}"))?;
    }
    let canon = p
        .canonicalize()
        .map_err(|e| format!("cannot open {shown}: {e}"))?;
    Ok((canon, !existed))
}

fn norm(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Same folder (symlinks resolved on both sides).
pub fn same_folder(a: &Path, b: &Path) -> bool {
    norm(a) == norm(b)
}

/// True when `cwd` is exactly the home folder.
pub fn is_home(cwd: &Path, home: Option<&Path>) -> bool {
    home.is_some_and(|h| same_folder(h, cwd))
}

/// The folder as shown to the user: the home folder (or a path below it) starts with `~`.
/// Other paths are shown as they are; no username appears except through the home folder.
pub fn display_path(p: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home {
        for (path, home) in [(p.to_path_buf(), h.to_path_buf()), (norm(p), norm(h))] {
            if let Ok(rest) = path.strip_prefix(&home) {
                let rest = rest.to_string_lossy();
                return if rest.is_empty() {
                    "~".to_string()
                } else {
                    format!("~/{}", rest.replace('\\', "/"))
                };
            }
        }
    }
    p.to_string_lossy().into_owned()
}

/// Terminal columns of `s` (CJK and other wide characters count 2).
pub fn width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Fit a path into `max` columns by cutting from the left: `…/projects/app`. Whole trailing
/// components are kept while they fit; a last component that is too long is cut from its left.
pub fn shorten_left(path: &str, max: usize) -> String {
    if width(path) <= max {
        return path.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let mut kept: Vec<&str> = Vec::new();
    // "…/" costs 2 columns.
    let mut used = 2;
    for c in comps.iter().rev() {
        let add = width(c) + usize::from(!kept.is_empty());
        if used + add > max {
            break;
        }
        used += add;
        kept.push(c);
    }
    if !kept.is_empty() {
        kept.reverse();
        return format!("…/{}", kept.join("/"));
    }
    // Not even the last component fits: keep its tail.
    let last = comps.last().copied().unwrap_or(path);
    let mut tail: Vec<char> = Vec::new();
    let mut w = 1; // the leading …
    for ch in last.chars().rev() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > max {
            break;
        }
        w += cw;
        tail.push(ch);
    }
    tail.reverse();
    format!("…{}", tail.into_iter().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn parses_cd_arguments() {
        let r = |s: &str| parse_cd_args(s);
        assert_eq!(r(""), None);
        assert_eq!(r("   "), None);
        assert_eq!(
            r("~/work"),
            Some(CdRequest {
                path: "~/work".into(),
                create: false
            })
        );
        assert_eq!(
            r("--new my app"),
            Some(CdRequest {
                path: "my app".into(),
                create: true
            })
        );
        assert_eq!(r("--new"), None);
        assert_eq!(r("--new   "), None);
        // `--newish` is a folder name, not the flag.
        assert!(!r("--newish").unwrap().create);
        assert_eq!(r("\"a b\"").unwrap().path, "a b");
        assert_eq!(r("--new 'x y'").unwrap().path, "x y");
    }

    #[test]
    fn resolves_tilde_relative_and_absolute() {
        let t = tmp();
        let home = t.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("projects/app")).unwrap();
        std::fs::create_dir_all(home.join("other")).unwrap();
        let h = Some(home.as_path());
        assert_eq!(resolve_existing("~", &home, h).unwrap(), home);
        assert_eq!(
            resolve_existing("~/projects/app", &home.join("other"), h).unwrap(),
            home.join("projects/app")
        );
        let base = home.join("projects");
        assert_eq!(
            resolve_existing("app", &base, h).unwrap(),
            home.join("projects/app")
        );
        assert_eq!(resolve_existing("..", &base, h).unwrap(), home);
        assert_eq!(
            resolve_existing("../other", &base, h).unwrap(),
            home.join("other")
        );
        let abs = home.join("other");
        assert_eq!(
            resolve_existing(abs.to_str().unwrap(), &base, h).unwrap(),
            abs
        );
        assert!(resolve_existing("~/x", &base, None)
            .unwrap_err()
            .contains("home folder is unknown"));
    }

    #[test]
    fn missing_and_non_directories_are_clear_errors() {
        let t = tmp();
        let home = t.path().canonicalize().unwrap();
        std::fs::write(home.join("file.txt"), "x").unwrap();
        let h = Some(home.as_path());
        let e = resolve_existing("nope", &home, h).unwrap_err();
        assert!(
            e.contains("no such folder") && e.contains("/cd --new nope"),
            "{e}"
        );
        let e = resolve_existing("file.txt", &home, h).unwrap_err();
        assert!(
            e.contains("is not a folder") && e.contains("~/file.txt"),
            "{e}"
        );
        assert!(!home.join("nope").exists(), "plain /cd never creates");
    }

    #[test]
    fn new_creates_nested_folders_only_when_asked() {
        let t = tmp();
        let home = t.path().canonicalize().unwrap();
        let h = Some(home.as_path());
        let (p, created) = resolve_new("proj/sub", &home, h).unwrap();
        assert!(created && p.is_dir());
        assert_eq!(p, home.join("proj/sub"));
        let (p2, created) = resolve_new("~/proj/sub", &home, h).unwrap();
        assert!(!created, "existing folder is reused, not an error");
        assert_eq!(p2, p);
        std::fs::write(home.join("f"), "x").unwrap();
        assert!(resolve_new("f", &home, h)
            .unwrap_err()
            .contains("not a folder"));
        assert!(resolve_new("f/inner", &home, h).is_err());
        assert!(resolve_new("a/../b", &home, h).unwrap_err().contains(".."));
        assert!(!home.join("a").exists() && !home.join("b").exists());
    }

    #[test]
    fn home_is_shown_as_tilde() {
        let h = Path::new("/home/me");
        assert_eq!(display_path(Path::new("/home/me"), Some(h)), "~");
        assert_eq!(
            display_path(Path::new("/home/me/projects/app"), Some(h)),
            "~/projects/app"
        );
        assert_eq!(
            display_path(Path::new("/home/mer/x"), Some(h)),
            "/home/mer/x"
        );
        assert_eq!(display_path(Path::new("/srv/app"), Some(h)), "/srv/app");
        assert_eq!(display_path(Path::new("/srv/app"), None), "/srv/app");
    }

    #[test]
    fn home_detection_uses_the_real_folder() {
        let t = tmp();
        let home = t.path().canonicalize().unwrap();
        std::fs::create_dir(home.join("sub")).unwrap();
        assert!(is_home(&home, Some(&home)));
        assert!(!is_home(&home.join("sub"), Some(&home)));
        assert!(!is_home(&home, None));
        #[cfg(unix)]
        {
            // A symlink OUTSIDE the home folder that points at it (e.g. /home/me -> /data/me).
            let outside = tmp();
            let link = outside.path().join("link");
            std::os::unix::fs::symlink(&home, &link).unwrap();
            assert!(is_home(&link, Some(&home)), "symlinked home still counts");
            assert_eq!(display_path(&link.join("sub"), Some(&home)), "~/sub");
        }
    }

    #[test]
    fn shortens_from_the_left_keeping_whole_components() {
        assert_eq!(shorten_left("~/projects/app", 14), "~/projects/app");
        assert_eq!(shorten_left("~/code/projects/app", 14), "…/projects/app");
        assert_eq!(shorten_left("~/code/projects/app", 13), "…/app");
        assert_eq!(shorten_left("/srv/www/site/app", 12), "…/site/app");
        assert_eq!(shorten_left("~/projects/app", 10), "…/app");
        assert_eq!(shorten_left("~/projects/app", 5), "…/app");
        // Not even "…/app" fits: keep the tail of the last component.
        assert_eq!(shorten_left("~/projects/application", 6), "…ation");
        assert_eq!(shorten_left("~/a", 0), "");
    }

    #[test]
    fn width_counts_cjk_as_two_columns() {
        assert_eq!(width("项目"), 4);
        assert_eq!(width("abc"), 3);
        let p = "~/项目/应用";
        assert_eq!(width(p), 2 + 4 + 1 + 4);
        assert_eq!(shorten_left(p, 11), p, "fits exactly");
        assert_eq!(shorten_left("~/x/项目/应用", 11), "…/项目/应用");
        assert_eq!(shorten_left(p, 10), "…/应用");
        for max in 1..14 {
            assert!(width(&shorten_left(p, max)) <= max, "max {max}");
        }
        // A wide last component cut at a column boundary never exceeds max.
        assert_eq!(shorten_left("~/项目应用", 5), "…应用");
        assert!(width(&shorten_left("~/项目应用", 4)) <= 4);
    }
}
