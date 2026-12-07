//! Slash commands from plain Markdown files (no plugin): the config dir's `commands/` and the
//! project's `.pipishrimp/commands/`.

use pipishrimp_plugins::{LoadOptions, Paths, PluginRegistry};
use std::path::Path;

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn load(config: &Path, work: &Path, disabled: bool) -> PluginRegistry {
    PluginRegistry::load(LoadOptions {
        paths: Some(Paths {
            config_dir: config.to_path_buf(),
            data_dir: config.join("data"),
        }),
        cli_version: "0.1.5".into(),
        reserved_commands: vec!["help".into(), "model".into()],
        workdir: Some(work.to_path_buf()),
        disabled,
    })
}

#[test]
fn markdown_files_become_slash_commands() {
    let cfg = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    write(
        &cfg.path().join("commands/review.md"),
        "---\ndescription: Review a change\nargument-hint: <path>\n---\nReview $ARGUMENTS carefully.\n",
    );
    write(
        &cfg.path().join("commands/standup.md"),
        "Summarise yesterday's commits.\n",
    );
    write(
        &work.path().join(".pipishrimp/commands/review.md"),
        "Project review of {{args}} following CONTRIBUTING.md.\n",
    );
    write(
        &work.path().join(".pipishrimp/commands/help.md"),
        "shadow\n",
    );
    write(&work.path().join(".pipishrimp/commands/Bad Name.md"), "x\n");
    write(
        &work.path().join(".pipishrimp/commands/notes.txt"),
        "not a command\n",
    );

    let reg = load(cfg.path(), work.path(), false);
    let mut names: Vec<_> = reg
        .commands()
        .iter()
        .map(|c| format!("{}:{}", c.plugin, c.name))
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["project:review", "user:standup"],
        "{:?}",
        reg.warnings()
    );
    assert!(reg
        .warnings()
        .iter()
        .any(|w| w.contains("/help") && w.contains("built-in")));
    assert!(reg.warnings().iter().any(|w| w.contains("Bad Name.md")));

    let x = reg.expand_command("/review src/auth.rs").unwrap();
    assert_eq!(
        x.prompt,
        "Project review of src/auth.rs following CONTRIBUTING.md.\n"
    );
    assert!(
        x.notice.contains(".pipishrimp/commands/review.md"),
        "{}",
        x.notice
    );
    let s = reg.expand_command("/standup").unwrap();
    assert_eq!(s.prompt, "Summarise yesterday's commits.\n");
    let s = reg.commands().iter().find(|c| c.name == "standup").unwrap();
    assert_eq!(s.description, "Summarise yesterday's commits.");
}

#[test]
fn arguments_placeholder_and_frontmatter() {
    let cfg = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    write(
        &cfg.path().join("commands/fix.md"),
        "---\ndescription: Fix an issue\nargument-hint: <issue>\n---\nFix issue $ARGUMENTS and add a test.\n",
    );
    let reg = load(cfg.path(), work.path(), false);
    let c = &reg.commands()[0];
    assert_eq!(c.description, "Fix an issue");
    assert_eq!(c.argument_hint.as_deref(), Some("<issue>"));
    assert_eq!(
        reg.expand_command("/fix #42").unwrap().prompt,
        "Fix issue #42 and add a test.\n"
    );
}

#[test]
fn no_plugins_turns_them_off_too_and_missing_dirs_are_fine() {
    let cfg = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    assert!(load(cfg.path(), work.path(), false).commands().is_empty());
    write(&cfg.path().join("commands/x.md"), "x\n");
    assert!(load(cfg.path(), work.path(), true).commands().is_empty());
}

#[test]
fn every_builtin_listed_as_reserved_is_refused() {
    let cfg = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    write(&cfg.path().join("commands/model.md"), "x\n");
    let reg = load(cfg.path(), work.path(), false);
    assert!(reg.commands().is_empty());
}
