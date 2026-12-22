//! A login shell (`bash -lc`) reads the profile, which reorders PATH (macOS `path_helper`) or
//! assigns it outright, so an activated virtualenv or nvm/pyenv loses to the system tools. The
//! parent's PATH is handed over in a private variable and put back in front.
//!
//! Std only: `pipishrimp-core` compiles this same file (`envinfo.rs`) for its probe of the shell.

use std::ffi::OsString;

/// Carries the parent's PATH through the login profile; the script unsets it.
pub const PARENT_PATH_VAR: &str = "PIPISHRIMP_PATH";

/// On the script's first line, so bash's line numbers do not move. Written so that neither a
/// profile that dropped the variable nor an empty PATH leaves an empty entry (the current folder).
const RESTORE_PATH: &str = r#"PATH="${PIPISHRIMP_PATH:+$PIPISHRIMP_PATH${PATH:+:}}$PATH"; export PATH; unset PIPISHRIMP_PATH; "#;

/// The script to give `bash -lc` and the variable to set for it; `None` (run it as it is) when
/// there is no PATH to keep. Only for the spawned process: never show or log the result.
pub fn keep_parent_path(script: &str, path: Option<OsString>) -> Option<(String, OsString)> {
    let path = path.filter(|p| !p.is_empty())?;
    Some((format!("{RESTORE_PATH}{script}"), path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_stays_on_the_first_line_and_an_empty_path_adds_none() {
        let (script, path) = keep_parent_path("echo a\nfalse", Some("/venv/bin".into())).unwrap();
        assert_eq!(script.lines().count(), 2);
        assert!(script.ends_with("unset PIPISHRIMP_PATH; echo a\nfalse"));
        assert_eq!(path, "/venv/bin");
        assert_eq!(keep_parent_path("true", Some("".into())), None);
        assert_eq!(keep_parent_path("true", None), None);
    }
}
