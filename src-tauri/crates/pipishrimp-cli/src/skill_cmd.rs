//! `pipishrimp skill install` and `pipishrimp skill show`: install the bundled Claude Code skill
//! that teaches Claude to delegate work through `pipishrimp relay`.

use std::io::Write;
use std::path::{Path, PathBuf};

pub const RELAY_SKILL: &str = include_str!("../skills/pipishrimp-relay/SKILL.md");

const SKILL_DIR: &str = "pipishrimp-relay";
const SKILL_FILE: &str = "SKILL.md";
const MANAGED_MARKER: &str = "pipishrimp-managed";

/// Default skills directory: `$HOME/.claude/skills` (`%USERPROFILE%\.claude\skills` on Windows).
pub fn default_base() -> Option<PathBuf> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".claude").join("skills"))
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
    }
}
