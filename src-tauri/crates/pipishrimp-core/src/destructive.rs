//! Detection of destructive tool calls.
//!
//! The core has no path/command sandbox; instead a call that deletes or
//! irreversibly rewrites things is **always confirmed by the user, every
//! time**, whatever the permission mode (`allow-all` included) and whatever
//! was granted earlier in the session. Where nobody can answer (headless
//! runs, orchestrator workers) the call is refused.
//!
//! Detection is deliberately conservative: a false positive costs one extra
//! prompt, a false negative costs data.

use pipishrimp_protocol::ToolCall;

/// Tool names whose purpose is deletion (MCP / plugin tools included).
fn name_is_destructive(name: &str) -> bool {
    // `<provider>__<tool>` -> look at the tool part.
    let tool = name
        .rsplit("__")
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    const VERBS: &[&str] = &[
        "delete", "remove", "rm", "unlink", "trash", "destroy", "drop", "purge", "wipe", "erase",
        "truncate", "rmdir",
    ];
    tool.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| VERBS.contains(&part))
}

/// Why `call` is destructive, or `None`.
pub fn reason(call: &ToolCall) -> Option<String> {
    if name_is_destructive(&call.name) {
        return Some(format!("tool \"{}\" deletes data", call.name));
    }
    if call.name == "execute_command" {
        let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
        let command = args.get("command")?.as_str()?;
        return command_reason(command);
    }
    None
}

/// Why the shell command is destructive, or `None`.
pub fn command_reason(command: &str) -> Option<String> {
    // Split into simple commands on every shell separator and quote, so that
    // `a && rm x`, `$(rm x)`, `bash -c "rm x"` and `xargs rm` are all seen.
    for segment in command.split(|c: char| {
        matches!(
            c,
            ';' | '&' | '|' | '(' | ')' | '`' | '"' | '\'' | '\n' | '{' | '}'
        )
    }) {
        let mut words = segment.split_whitespace().peekable();
        let mut wrapped = false;
        // Skip env assignments and wrappers.
        while let Some(w) = words.peek().copied() {
            let base = w.rsplit('/').next().unwrap_or(w);
            let is_assign = w.contains('=') && !w.starts_with('-') && !w.starts_with('=');
            if is_assign
                || matches!(
                    base,
                    "sudo"
                        | "doas"
                        | "command"
                        | "env"
                        | "nohup"
                        | "time"
                        | "nice"
                        | "xargs"
                        | "exec"
                        | "builtin"
                        | "timeout"
                        | "setsid"
                        | "stdbuf"
                        | "ionice"
                        | "caffeinate"
                        | "watch"
                        | "-exec"
                        | "!"
                        | "then"
                        | "do"
                        | "else"
                )
                || w.starts_with('-') && matches!(base, "-exec" | "-execdir")
            {
                words.next();
                if !is_assign {
                    wrapped = true;
                }
                continue;
            }
            break;
        }
        let Some(first) = words.next() else { continue };
        let first = first.trim_start_matches('\\');
        let prog = first.rsplit('/').next().unwrap_or(first);
        let rest: Vec<&str> = words.collect();
        // After a wrapper (`sudo -u root rm x`, `xargs -I{} rm {}`, `timeout 5 rm x`) the real
        // command can be any later word: look at all of them.
        if wrapped {
            for w in std::iter::once(&first).chain(rest.iter()) {
                let b = w.trim_start_matches('\\');
                let b = b.rsplit('/').next().unwrap_or(b);
                if matches!(b, "rm" | "rmdir" | "unlink" | "shred" | "srm") {
                    return Some(format!("`{b}` deletes files"));
                }
            }
        }
        let has = |f: &str| rest.contains(&f);
        match prog {
            "rm" | "rmdir" | "unlink" | "shred" | "srm" => {
                return Some(format!("`{prog}` deletes files"))
            }
            "dd" | "truncate" | "mkfs" => return Some(format!("`{prog}` overwrites data")),
            p if p.starts_with("mkfs.") => return Some(format!("`{p}` formats a device")),
            "diskutil"
                if rest
                    .iter()
                    .any(|w| w.to_ascii_lowercase().contains("erase") || *w == "partitionDisk") =>
            {
                return Some("`diskutil` erases a disk".into())
            }
            "find" if has("-delete") => return Some("`find -delete` deletes files".into()),
            "git" => {
                // `git -C dir clean ...`: the subcommand is the first word that names one.
                const SUBS: &[&str] = &[
                    "clean", "reset", "push", "branch", "checkout", "restore", "stash", "tag", "rm",
                ];
                let sub = rest
                    .iter()
                    .find(|w| SUBS.contains(*w))
                    .copied()
                    .unwrap_or("");
                let force = rest.iter().any(|w| {
                    matches!(
                        *w,
                        "-f" | "--force"
                            | "--force-with-lease"
                            | "--hard"
                            | "--delete"
                            | "-D"
                            | "-d"
                    ) || w.starts_with("--force")
                        || w.starts_with('+')
                });
                match sub {
                    "clean" => return Some("`git clean` deletes untracked files".into()),
                    "rm" => return Some("`git rm` deletes files".into()),
                    "reset" if has("--hard") => {
                        return Some("`git reset --hard` discards uncommitted work".into())
                    }
                    "push" if force => {
                        return Some("`git push` rewrites or deletes remote history".into())
                    }
                    "branch" if rest.iter().any(|w| matches!(*w, "-D" | "-d" | "--delete")) => {
                        return Some("`git branch -d` deletes a branch".into())
                    }
                    "checkout" | "restore" if rest.iter().any(|w| *w == "." || *w == "--") => {
                        return Some(format!("`git {sub}` discards working-tree changes"))
                    }
                    "stash" if rest.iter().any(|w| matches!(*w, "drop" | "clear")) => {
                        return Some("`git stash` drops stashed work".into())
                    }
                    "tag" if rest.iter().any(|w| matches!(*w, "-d" | "--delete")) => {
                        return Some("`git tag -d` deletes a tag".into())
                    }
                    _ => {}
                }
            }
            "mv" if rest.contains(&"/dev/null") => {
                return Some("`mv` to /dev/null deletes files".into())
            }
            _ => {}
        }
        // `find ... -exec rm`: the `rm` shows up as an argument.
        if prog == "find" && rest.iter().any(|w| matches!(*w, "rm" | "unlink" | "shred")) {
            return Some("`find -exec rm` deletes files".into());
        }
    }
    // Quotes split `find . -name '*.o' -delete` into pieces; look at the whole line.
    let toks: Vec<&str> = command.split_whitespace().collect();
    if toks.iter().any(|t| t.rsplit('/').next() == Some("find")) && toks.contains(&"-delete") {
        return Some("`find -delete` deletes files".into());
    }
    // `> file` truncation.
    if command.contains(">|") {
        return Some("redirection with `>|` overwrites a file".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(c: &str) -> Option<String> {
        command_reason(c)
    }

    #[test]
    fn flags_deletions() {
        for c in [
            "rm foo",
            "rm -rf build",
            "sudo rm -rf /tmp/x",
            "cd x && rm -r y",
            "echo hi; rmdir d",
            "bash -c \"rm -rf x\"",
            "ls | xargs rm",
            "find . -name '*.o' -delete",
            r"find . -name x -exec rm {} \;",
            "FOO=1 /bin/rm a",
            "git clean -fd",
            "git reset --hard HEAD~1",
            "git push --force origin main",
            "git push origin +main",
            "git push origin --delete old",
            "git branch -D old",
            "git checkout -- .",
            "git stash drop",
            "dd if=/dev/zero of=img",
            "$(rm x)",
            "unlink a",
            "shred -u secret",
            "xargs -I{} rm {}",
            "ls | xargs -n1 rm -f",
            "sudo -u root rm -rf /var/x",
            "timeout 5 rm big.iso",
            r"\rm file",
            "git -C ../other clean -fdx",
            "git rm old.txt",
            "nice -n 5 rm -r build",
        ] {
            assert!(cmd(c).is_some(), "{c} should be destructive");
        }
    }

    #[test]
    fn leaves_safe_commands_alone() {
        for c in [
            "ls -la",
            "git status",
            "git push origin main",
            "git reset --soft HEAD~1",
            "git checkout main",
            "git branch feature",
            "cargo build",
            "cat rmfile.txt",
            "echo format",
            "grep -rn rm src",
            "mkdir -p a/b",
            "cp a b",
            "git -C sub status",
            "git log --oneline",
            "xargs echo hi",
            "sudo ls /root",
            "timeout 5 cargo test",
            "git commit -m \"clean up rm\"",
        ] {
            assert!(
                cmd(c).is_none(),
                "{c} should not be destructive: {:?}",
                cmd(c)
            );
        }
    }

    #[test]
    fn flags_deleting_tool_names() {
        let t = |n: &str| ToolCall {
            id: "1".into(),
            name: n.into(),
            arguments: "{}".into(),
        };
        assert!(reason(&t("delete_file")).is_some());
        assert!(reason(&t("fs__remove_directory")).is_some());
        assert!(reason(&t("db__drop_table")).is_some());
        assert!(reason(&t("read_file")).is_none());
        assert!(reason(&t("write_file")).is_none());
        assert!(reason(&t("fs__format_text")).is_none());
    }

    #[test]
    fn execute_command_arguments_are_inspected() {
        let c = ToolCall {
            id: "1".into(),
            name: "execute_command".into(),
            arguments: serde_json::json!({"command": "rm -rf node_modules"}).to_string(),
        };
        assert!(reason(&c).is_some());
        let ok = ToolCall {
            arguments: serde_json::json!({"command": "ls"}).to_string(),
            ..c
        };
        assert!(reason(&ok).is_none());
    }
}
