//! `pipishrimp skill install` and `pipishrimp skill show`: install the bundled relay skill
//! that teaches coding agents to delegate work through `pipishrimp relay`.

use std::io::Write;
use std::path::{Path, PathBuf};

pub const RELAY_SKILL: &str = include_str!("../skills/pipishrimp-relay/SKILL.md");

const SKILL_DIR: &str = "pipishrimp-relay";
const SKILL_FILE: &str = "SKILL.md";
const MANAGED_MARKER: &str = "pipishrimp-managed";

/// User home directory (`$HOME`, or `%USERPROFILE%` on Windows).
pub fn default_home() -> Option<PathBuf> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Default skills directory: `$HOME/.claude/skills` (`%USERPROFILE%\.claude\skills` on Windows).
pub fn default_base() -> Option<PathBuf> {
    default_home().map(|h| h.join(".claude").join("skills"))
}

/// Default skills directories for `home`: `~/.claude/skills`, plus `~/.agents/skills` when
/// `~/.agents`, `~/.codex` or `~/.cursor` exists.
pub fn default_bases(home: &Path) -> Vec<PathBuf> {
    let mut bases = vec![home.join(".claude").join("skills")];
    if [".agents", ".codex", ".cursor"]
        .iter()
        .any(|d| home.join(d).exists())
    {
        bases.push(home.join(".agents").join("skills"));
    }
    bases
}

fn canonical_target(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        if cur.symlink_metadata().is_ok() {
            break;
        }
        missing.push(name.to_os_string());
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in missing.into_iter().rev() {
        base.push(part);
    }
    base
}

/// Install `SKILL.md` into each `<base>/pipishrimp-relay/SKILL.md`, skipping entries that
/// resolve to the same file. Continues after failures and returns 1 if any failed.
pub fn install_many<W: Write>(w: &mut W, bases: &[PathBuf], force: bool) -> i32 {
    let mut seen = Vec::new();
    let mut exit = 0;
    for base in bases {
        let path = base.join(SKILL_DIR).join(SKILL_FILE);
        let canon = canonical_target(&path);
        if seen.contains(&canon) {
            continue;
        }
        if install(w, base, force) != 0 {
            exit = 1;
        }
        seen.push(canonical_target(&path));
    }
    exit
}

fn write_skill(dir: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(path, RELAY_SKILL)
}

/// Install `SKILL.md` into `<base>/pipishrimp-relay/SKILL.md`. Returns the exit code.
pub fn install<W: Write>(w: &mut W, base: &Path, force: bool) -> i32 {
    let dir = base.join(SKILL_DIR);
    let path = dir.join(SKILL_FILE);
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(e) = write_skill(&dir, &path) {
                let _ = writeln!(w, "skill install: {e}");
                return 1;
            }
            let _ = writeln!(w, "installed {}", path.display());
            0
        }
        Err(e) => {
            let _ = writeln!(w, "skill install: {e}");
            1
        }
        Ok(existing) if existing == RELAY_SKILL => {
            let _ = writeln!(w, "already up to date: {}", path.display());
            0
        }
        Ok(existing) if existing.contains(MANAGED_MARKER) => {
            if let Err(e) = write_skill(&dir, &path) {
                let _ = writeln!(w, "skill install: {e}");
                return 1;
            }
            let _ = writeln!(w, "updated {}", path.display());
            0
        }
        Ok(_) if force => {
            if let Err(e) = write_skill(&dir, &path) {
                let _ = writeln!(w, "skill install: {e}");
                return 1;
            }
            let _ = writeln!(w, "replaced {}", path.display());
            0
        }
        Ok(_) => {
            let _ = writeln!(
                w,
                "skill install: {} already exists and is not managed by pipishrimp; use --force to replace it",
                path.display()
            );
            1
        }
    }
}

/// Print the embedded skill text. Returns the exit code.
pub fn show<W: Write>(w: &mut W) -> i32 {
    let _ = w.write_all(RELAY_SKILL.as_bytes());
    0
}

/// Managed relay skill files under [`default_bases`] whose content differs from this version.
/// Entries that resolve to the same file are listed once. Never writes anything.
pub fn outdated_paths(home: &Path) -> Vec<PathBuf> {
    let mut seen = Vec::new();
    let mut outdated = Vec::new();
    for base in default_bases(home) {
        let path = base.join(SKILL_DIR).join(SKILL_FILE);
        let canon = canonical_target(&path);
        if seen.contains(&canon) {
            continue;
        }
        seen.push(canon);
        if let Ok(existing) = std::fs::read_to_string(&path) {
            if existing.contains(MANAGED_MARKER) && existing != RELAY_SKILL {
                outdated.push(path);
            }
        }
    }
    outdated
}

/// Note line when one or more managed relay skill files are from another version of pipishrimp.
pub fn outdated_note(home: &Path) -> Option<String> {
    let paths = outdated_paths(home);
    if paths.is_empty() {
        return None;
    }
    let shown: Vec<String> = paths
        .iter()
        .map(|p| crate::relay::printable(&p.to_string_lossy()))
        .collect();
    Some(format!(
        "note: the relay skill in {} is from another version of pipishrimp; refresh it with: pipishrimp skill install",
        shown.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill_path(base: &Path) -> PathBuf {
        base.join(SKILL_DIR).join(SKILL_FILE)
    }

    #[test]
    fn install_into_empty_dir_writes_skill() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let code = install(&mut out, dir.path(), false);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("installed "), "{text}");
        assert_eq!(
            std::fs::read_to_string(skill_path(dir.path())).unwrap(),
            RELAY_SKILL
        );
    }

    #[test]
    fn second_install_is_already_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        assert_eq!(install(&mut out, dir.path(), false), 0);
        out.clear();
        assert_eq!(install(&mut out, dir.path(), false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("already up to date: "), "{text}");
    }

    #[test]
    fn older_managed_file_is_updated() {
        let dir = tempfile::tempdir().unwrap();
        let path = skill_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "pipishrimp-managed old").unwrap();
        let mut out = Vec::new();
        assert_eq!(install(&mut out, dir.path(), false), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("updated "), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), RELAY_SKILL);
    }

    #[test]
    fn foreign_file_is_refused_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = skill_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mine").unwrap();
        let mut out = Vec::new();
        assert_eq!(install(&mut out, dir.path(), false), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("--force"), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }

    #[test]
    fn foreign_file_is_replaced_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = skill_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "mine").unwrap();
        let mut out = Vec::new();
        assert_eq!(install(&mut out, dir.path(), true), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("replaced "), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), RELAY_SKILL);
    }

    #[test]
    fn show_outputs_embedded_skill() {
        let mut out = Vec::new();
        assert_eq!(show(&mut out), 0);
        assert_eq!(String::from_utf8(out).unwrap(), RELAY_SKILL);
    }

    #[test]
    fn embedded_skill_has_frontmatter_and_marker() {
        assert!(RELAY_SKILL.starts_with("---\nname: pipishrimp-relay"));
        assert!(RELAY_SKILL.contains("pipishrimp-managed"));
        assert!(RELAY_SKILL.lines().count() <= 60);
        assert!(RELAY_SKILL.len() <= 4000);
        assert!(RELAY_SKILL.contains("`pipishrimp relay-clean <id> --yes`"));
        assert!(RELAY_SKILL.contains("would be lost with `git worktree remove --force`"));
        assert!(!RELAY_SKILL.contains("add `--force`"));
    }

    #[test]
    fn default_install_without_codex_writes_only_claude() {
        let home = tempfile::tempdir().unwrap();
        let bases = default_bases(home.path());
        assert_eq!(bases, vec![home.path().join(".claude").join("skills")]);
        let mut out = Vec::new();
        assert_eq!(install_many(&mut out, &bases, false), 0);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(skill_path(&home.path().join(".claude").join("skills")).exists());
        assert!(!home.path().join(".agents").exists());
    }

    #[test]
    fn default_install_with_codex_writes_claude_and_agents() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let bases = default_bases(home.path());
        let mut out = Vec::new();
        assert_eq!(install_many(&mut out, &bases, false), 0);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        for base in &bases {
            assert_eq!(
                std::fs::read_to_string(skill_path(base)).unwrap(),
                RELAY_SKILL
            );
        }
    }

    #[test]
    fn install_many_writes_other_when_one_is_refused() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let claude = home.path().join(".claude").join("skills");
        let agents = home.path().join(".agents").join("skills");
        let foreign = skill_path(&claude);
        std::fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        std::fs::write(&foreign, "mine").unwrap();
        let mut out = Vec::new();
        let code = install_many(&mut out, &default_bases(home.path()), false);
        assert_eq!(code, 1);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "mine");
        assert_eq!(
            std::fs::read_to_string(skill_path(&agents)).unwrap(),
            RELAY_SKILL
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_many_with_symlinked_folders_writes_once() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::os::unix::fs::symlink(
            home.path().join(".claude").join("skills"),
            agents.join("skills"),
        )
        .unwrap();
        let mut out = Vec::new();
        let code = install_many(&mut out, &default_bases(home.path()), false);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert_eq!(
            std::fs::read_to_string(skill_path(&home.path().join(".claude").join("skills")))
                .unwrap(),
            RELAY_SKILL
        );
    }

    #[test]
    fn outdated_note_checks_marker_and_does_not_write() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        let claude = skill_path(&home.path().join(".claude").join("skills"));
        let agents = skill_path(&home.path().join(".agents").join("skills"));
        assert_eq!(outdated_note(home.path()), None);

        // User-owned file without marker is ignored.
        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(&claude, "mine").unwrap();
        assert_eq!(outdated_note(home.path()), None);

        // Outdated managed file in agents is reported once and left untouched.
        std::fs::create_dir_all(agents.parent().unwrap()).unwrap();
        std::fs::write(&agents, "pipishrimp-managed old\n").unwrap();
        let note = outdated_note(home.path()).unwrap();
        assert_eq!(note.lines().count(), 1, "{note}");
        assert!(
            note.starts_with("note: the relay skill in ")
                && note.contains(&agents.to_string_lossy().into_owned())
                && note.ends_with(
                    "is from another version of pipishrimp; refresh it with: pipishrimp skill install"
                ),
            "{note}"
        );
        assert_eq!(
            std::fs::read_to_string(&agents).unwrap(),
            "pipishrimp-managed old\n"
        );

        // Both outdated -> single line listing both.
        std::fs::write(&claude, "pipishrimp-managed older\n").unwrap();
        let both = outdated_note(home.path()).unwrap();
        assert_eq!(both.lines().count(), 1, "{both}");
        assert!(
            both.contains(&claude.to_string_lossy().into_owned())
                && both.contains(&agents.to_string_lossy().into_owned()),
            "{both}"
        );

        // Current version -> no note.
        std::fs::write(&claude, RELAY_SKILL).unwrap();
        std::fs::write(&agents, RELAY_SKILL).unwrap();
        assert_eq!(outdated_note(home.path()), None);
    }
}
