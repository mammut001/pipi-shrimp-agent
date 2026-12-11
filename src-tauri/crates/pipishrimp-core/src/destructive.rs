//! Detection of destructive tool calls.
//!
//! The core has no path/command sandbox; instead a call that deletes or
//! irreversibly rewrites things is **always confirmed by the user, every
//! time**, whatever the permission mode (`allow-all` included) and whatever
//! was granted earlier in the session. Where nobody can answer (headless
//! runs, orchestrator workers) the call is refused.
//!
//! Detection is best-effort and deliberately conservative: a false positive
//! costs one extra prompt, a false negative costs data. It covers file
//! deletion, destructive git, disk/device writes, container/cluster deletes and
//! tools that are *named* like deletions, plus well-known deletion calls inside
//! scripting one-liners (`shutil.rmtree`, `fs.rmSync`, ...). It does not try to understand arbitrary
//! scripts (`> file` truncation, `sed -i`, `mv` over a file, obfuscated commands).

use pipishrimp_protocol::ToolCall;

/// Words that mean "delete" when they are a whole token of a tool name.
const NAME_VERBS: &[&str] = &[
    "delete",
    "del",
    "remove",
    "rm",
    "unlink",
    "trash",
    "destroy",
    "drop",
    "purge",
    "wipe",
    "erase",
    "truncate",
    "rmdir",
    "kill",
    "rimraf",
    "shred",
    "prune",
    "uninstall",
    "terminate",
    "nuke",
    "obliterate",
    "undeploy",
];
/// Verbs long enough to be recognised as the *start* of a joined token (`deletefile`).
const PREFIX_VERBS: &[&str] = &[
    "delete", "remove", "unlink", "trash", "destroy", "purge", "wipe", "erase", "truncate", "rmdir",
];

/// Lowercase `camelCase` / `PascalCase` words apart: `deleteFile` -> `delete_file`.
fn split_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_lower = false;
    for c in s.chars() {
        if c.is_ascii_uppercase() && prev_lower {
            out.push('_');
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Tool names whose purpose is deletion (MCP / plugin tools included).
fn name_is_destructive(name: &str) -> bool {
    // `<provider>__<tool>` -> look at the tool part.
    let tool = split_camel(name.rsplit("__").next().unwrap_or(name));
    let parts: Vec<&str> = tool
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .collect();
    // `force_push`, `push-force`: rewrites remote history.
    if parts.contains(&"force") && parts.contains(&"push") {
        return true;
    }
    parts.iter().any(|part| {
        NAME_VERBS.contains(part)
            || PREFIX_VERBS
                .iter()
                .any(|v| part.starts_with(v) && part.len() > v.len())
    })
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

const WRAPPERS: &[&str] = &[
    "sudo",
    "doas",
    "command",
    "env",
    "nohup",
    "time",
    "nice",
    "xargs",
    "exec",
    "builtin",
    "timeout",
    "setsid",
    "stdbuf",
    "ionice",
    "caffeinate",
    "watch",
    "-exec",
    "-execdir",
    "!",
    "if",
    "elif",
    "while",
    "until",
    "then",
    "do",
    "else",
];
/// Deletion calls of scripting languages (matched anywhere in the command text).
const DELETE_APIS: &[&str] = &[
    "shutil.rmtree",
    "os.remove(",
    "os.unlink(",
    "os.rmdir(",
    "os.removedirs(",
    ".unlink(",
    "rmSync(",
    "unlinkSync(",
    "rmdirSync(",
    "fs.rm(",
    "fs.unlink(",
    "fs.rmdir(",
    "FileUtils.rm",
    "File.delete",
    "Files.delete",
    "rmtree(",
];
const RM_LIKE: &[&str] = &["rm", "rmdir", "unlink", "shred", "srm"];
const GIT_SUBS: &[&str] = &[
    "clean", "reset", "push", "branch", "checkout", "restore", "switch", "stash", "tag", "rm",
];

/// Analyse one simple command: `words[0]` is the program.
fn analyze(words: &[&str]) -> Option<String> {
    let first = words.first()?.trim_start_matches('\\');
    let prog = first.rsplit('/').next().unwrap_or(first);
    let rest = &words[1..];
    let has = |f: &str| rest.contains(&f);
    if RM_LIKE.contains(&prog) {
        return Some(format!("`{prog}` deletes files"));
    }
    match prog {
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
        "find"
            if rest
                .iter()
                .any(|w| RM_LIKE.contains(&w.rsplit('/').next().unwrap_or(w))) =>
        {
            return Some("`find -exec rm` deletes files".into())
        }
        "rsync" if rest.iter().any(|w| w.starts_with("--delete")) => {
            return Some("`rsync --delete` removes files at the destination".into())
        }
        "rsync" if has("--remove-source-files") => {
            return Some("`rsync --remove-source-files` deletes the source files".into())
        }
        "docker" | "podman" => {
            let sub = rest
                .iter()
                .find(|w| !w.starts_with('-'))
                .copied()
                .unwrap_or("");
            let obj_rm = matches!(sub, "volume" | "network" | "image" | "container" | "system")
                && rest.iter().any(|w| matches!(*w, "rm" | "prune"));
            if matches!(sub, "rm" | "rmi" | "prune") || obj_rm {
                return Some(format!(
                    "`{prog} {sub}` removes containers, images or volumes"
                ));
            }
        }
        "kubectl" | "oc" if has("delete") => {
            return Some(format!("`{prog} delete` removes cluster resources"))
        }
        "git" => {
            // `git -C dir clean ...`: the subcommand is the first word that is neither a global
            // option nor its value; `git grep stash` is a grep, not a stash.
            let mut words = rest.iter();
            let mut sub = "";
            while let Some(w) = words.next() {
                if matches!(
                    *w,
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
                ) {
                    words.next();
                } else if !w.starts_with('-') {
                    sub = if GIT_SUBS.contains(w) { w } else { "" };
                    break;
                }
            }
            // Short flags can be combined: `-fu`, `-df`.
            let short_has = |c: char| {
                rest.iter().any(|w| {
                    w.starts_with('-') && !w.starts_with("--") && w.len() > 1 && w[1..].contains(c)
                })
            };
            let force = short_has('f')
                || rest.iter().any(|w| {
                    matches!(*w, "--delete" | "-D")
                        || w.starts_with("--force")
                        || w.starts_with('+')
                });
            // `git push origin :branch` deletes a remote branch.
            let remote_delete = rest.iter().any(|w| w.starts_with(':') && w.len() > 1);
            match sub {
                // `git clean -n` and `--dry-run` only list what would be removed.
                "clean" if !(has("-n") || has("--dry-run")) => {
                    return Some("`git clean` deletes untracked files".into())
                }
                "rm" => return Some("`git rm` deletes files".into()),
                "reset" if has("--hard") => {
                    return Some("`git reset --hard` discards uncommitted work".into())
                }
                "push" if force || remote_delete => {
                    return Some("`git push` rewrites or deletes remote history".into())
                }
                "branch" if rest.iter().any(|w| matches!(*w, "-D" | "-d" | "--delete")) => {
                    return Some("`git branch -d` deletes a branch".into())
                }
                "checkout" | "switch" if force || has("--discard-changes") => {
                    return Some(format!("`git {sub} -f` discards working-tree changes"))
                }
                "checkout" if has(".") || has("--") => {
                    return Some("`git checkout` discards working-tree changes".into())
                }
                // `git restore --staged` only unstages; anything else overwrites files.
                "restore" if !has("--staged") || has("--worktree") => {
                    return Some("`git restore` overwrites working-tree files".into())
                }
                "stash" if rest.iter().any(|w| matches!(*w, "drop" | "clear")) => {
                    return Some("`git stash` drops stashed work".into())
                }
                // `git stash` / `push` / `save` / `-u` / `-m msg` hide uncommitted work; the
                // subcommands below only read or bring it back.
                "stash"
                    if !rest.iter().any(|w| {
                        matches!(
                            *w,
                            "list" | "show" | "pop" | "apply" | "branch" | "create" | "store"
                        )
                    }) =>
                {
                    return Some("`git stash` sets aside uncommitted work".into())
                }
                "tag" if rest.iter().any(|w| matches!(*w, "-d" | "--delete")) => {
                    return Some("`git tag -d` deletes a tag".into())
                }
                _ => {}
            }
        }
        "mv" if has("/dev/null") => return Some("`mv` to /dev/null deletes files".into()),
        _ => {}
    }
    None
}

/// The reason with its first backtick-quoted span (the program name) replaced by the simple
/// command's text: whitespace collapsed, cut to 80 characters.
fn name_segment(reason: &str, segment: &str) -> String {
    let text = segment.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if text.chars().count() > 80 {
        format!("{}...", text.chars().take(80).collect::<String>())
    } else {
        text
    };
    let Some(open) = reason.find('`') else {
        return reason.to_string();
    };
    let Some(len) = reason[open + 1..].find('`') else {
        return reason.to_string();
    };
    let close = open + 1 + len;
    format!("{}`{text}`{}", &reason[..open], &reason[close + 1..])
}

/// Inside a quoted string, whitespace and shell separators are kept from splitting the command:
/// they become this character (not whitespace, never typed), shown as a space again in reasons.
const HELD: char = '\u{1f}';

/// A quoted string of a command line, and the words before it in its simple command.
struct Quoted {
    text: String,
    double: bool,
    before: String,
}

/// The command line with quoted strings kept whole (quotes included, inner spaces and separators
/// held), and the quoted strings themselves. A backslash escapes the next character outside single
/// quotes; an unterminated quote ends the line.
fn hold_quotes(command: &str) -> (String, Vec<Quoted>) {
    let mut plain = String::with_capacity(command.len());
    let mut quoted = Vec::new();
    let mut chars = command.chars().peekable();
    let mut segment_start = 0;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                plain.push(c);
                if let Some(n) = chars.next() {
                    plain.push(n);
                }
            }
            '\'' | '"' => {
                let before = plain[segment_start..].to_string();
                let mut text = String::new();
                plain.push(c);
                while let Some(n) = chars.next() {
                    if n == c {
                        break;
                    }
                    if n == '\\' && c == '"' {
                        if let Some(e) = chars.next() {
                            text.push(e);
                            plain.push(HELD);
                            continue;
                        }
                    }
                    text.push(n);
                    let sep = n.is_whitespace()
                        || matches!(n, ';' | '&' | '|' | '(' | ')' | '`' | '{' | '}');
                    plain.push(if sep { HELD } else { n });
                }
                plain.push(c);
                quoted.push(Quoted {
                    text,
                    double: c == '"',
                    before,
                });
            }
            _ => {
                if is_separator(c) {
                    segment_start = plain.len() + c.len_utf8();
                }
                plain.push(c);
            }
        }
    }
    (plain, quoted)
}

fn is_separator(c: char) -> bool {
    matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '\n' | '{' | '}')
}

/// Whether the shell runs this quoted string as a command: the argument of `-c`/`eval`/`exec`,
/// a command for `ssh host`, `watch` or `parallel`, or a `$(..)`/backtick substitution inside
/// double quotes. Anything else (`rg "truncate"`, `git commit -m "rm dead code"`) is data.
fn runs_as_command(q: &Quoted) -> bool {
    if q.double && (q.text.contains("$(") || q.text.contains('`')) {
        return true;
    }
    let words: Vec<&str> = q.before.split_whitespace().collect();
    let last = words.last().copied().unwrap_or("");
    let flag_c = last.starts_with('-') && !last.starts_with("--") && last.ends_with('c');
    flag_c
        || matches!(last, "eval" | "exec")
        || words.iter().any(|w| {
            matches!(
                w.rsplit('/').next().unwrap_or(w),
                "ssh" | "watch" | "parallel"
            )
        })
}

/// Interpreters whose one-liners and here-documents are searched for deletion calls.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "python2", "node", "ruby", "perl", "deno", "bun", "php", "nodejs",
];

/// Why the shell command is destructive, or `None`.
pub fn command_reason(command: &str) -> Option<String> {
    // A backslash-newline joins two lines into one command (`git reset \` / `--hard`).
    let joined = command.replace("\\\r\n", " ").replace("\\\n", " ");
    let (plain, quoted) = hold_quotes(&joined);
    // Split into simple commands on every shell separator, so that `a && rm x`, `$(rm x)` and
    // `xargs rm` are all seen. Quoted strings stay inside their command as arguments.
    for raw in plain.split(is_separator) {
        let segment = raw.replace(HELD, " ");
        // Quotes around a word do not change the program it names (`"rm" -rf x`).
        let owned: Vec<String> = raw
            .split_whitespace()
            .map(|w| w.replace(['"', '\''], ""))
            .collect();
        let words: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut i = 0;
        let mut wrapped = false;
        // Skip env assignments and wrappers.
        while i < words.len() {
            let w = words[i];
            let base = w.rsplit('/').next().unwrap_or(w);
            let is_assign = w.contains('=') && !w.starts_with('-') && !w.starts_with('=');
            if is_assign || WRAPPERS.contains(&base) {
                if !is_assign {
                    wrapped = true;
                }
                i += 1;
            } else {
                break;
            }
        }
        if i >= words.len() {
            continue;
        }
        // After a wrapper with arguments (`sudo -u root git clean`, `timeout 5 rm x`,
        // `xargs -I{} rm {}`) the real command can start at any later word.
        let last = if wrapped { words.len() } else { i + 1 };
        for start in i..last {
            if let Some(r) = analyze(&words[start..]) {
                return Some(name_segment(&r, &segment));
            }
        }
    }
    // A quoted string the shell runs: `bash -c "rm -rf x"`, `ssh host 'rm x'`, `echo "$(rm x)"`.
    for q in quoted.iter().filter(|q| runs_as_command(q)) {
        if let Some(r) = command_reason(&q.text) {
            return Some(r);
        }
    }
    // Quotes split `find . -name '*.o' -delete` into pieces; look at the whole line.
    let toks: Vec<&str> = joined.split_whitespace().collect();
    if toks.iter().any(|t| t.rsplit('/').next() == Some("find")) && toks.contains(&"-delete") {
        return Some("`find -delete` deletes files".into());
    }
    // `python -c "shutil.rmtree(..)"`, `node -e "fs.rmSync(..)"`, `ruby -e "FileUtils.rm_rf(..)"`:
    // the deletion happens inside the interpreter, so look for the well-known calls when the line
    // runs one (a `grep "shutil.rmtree"` only reads). A false positive costs one confirmation.
    let runs_interpreter = plain
        .split(|c: char| c.is_whitespace() || is_separator(c))
        .any(|w| {
            let base = w.rsplit('/').next().unwrap_or(w);
            INTERPRETERS.contains(&base)
                || INTERPRETERS.iter().any(|i| {
                    base.strip_prefix(i)
                        .is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.'))
                })
        });
    if runs_interpreter {
        if let Some(api) = DELETE_APIS.iter().find(|a| joined.contains(**a)) {
            return Some(format!("`{api}` deletes files"));
        }
    }
    // `>|` forces a redirect over an existing file.
    if plain.contains(">|") {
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
            "git stash",
            "git stash push",
            "git stash save",
            "git stash -u",
            "git stash -m wip",
            "git -C sub stash push -- a.py",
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
            "git restore src/lib.rs",
            "git checkout -f",
            "git switch -f main",
            "git push -fu origin main",
            "git push origin :old-branch",
            "if rm x; then echo ok; fi",
            "while rm x; do :; done",
            "sudo -u root git clean -fd",
            "timeout 5 git push --force",
            "nice -n 5 git clean -fd",
            "docker rm -f web",
            "docker system prune -af",
            "docker volume rm data",
            "kubectl delete pod web",
            "rsync -a --delete src/ dst/",
        ] {
            assert!(cmd(c).is_some(), "{c} should be destructive");
        }
    }

    #[test]
    fn flags_deletions_hidden_behind_full_paths_and_interpreters() {
        for c in [
            r"find . -exec /bin/rm {} \;",
            "find . -type f -exec /usr/bin/rm -f {} +",
            "rsync -a --remove-source-files src/ dst/",
            "python3 -c \"import shutil; shutil.rmtree('build')\"",
            "python3 -c 'import os; os.remove(\"a\")'",
            "python -c \"import pathlib; pathlib.Path('x').unlink()\"",
            "node -e \"require('fs').rmSync('x',{recursive:true})\"",
            "ruby -e 'FileUtils.rm_rf(\"x\")'",
        ] {
            assert!(cmd(c).is_some(), "{c}");
        }
    }

    #[test]
    fn interpreters_that_do_not_delete_are_left_alone() {
        for c in [
            "python3 -c \"print(1)\"",
            "python3 script.py",
            "node -e \"console.log(require('fs').readFileSync('a','utf8'))\"",
            "rsync -a src/ dst/",
            "find . -name '*.rs' -exec grep -l foo {} +",
            "cargo test",
        ] {
            assert!(cmd(c).is_none(), "{c}");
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
            "git restore --staged src/lib.rs",
            "git checkout main",
            "git push -u origin feature",
            "docker ps",
            "docker run --rm alpine true",
            "kubectl get pods",
            "git stash list",
            "git grep stash",
            "git log --grep=reset --hard",
            "git -c core.pager=cat grep clean",
            "git stash show",
            "git stash pop",
            "git stash apply",
            "git stash pop stash@{0}",
            "git clean -n",
            "git clean --dry-run",
            "rsync -a src/ dst/",
        ] {
            assert!(
                cmd(c).is_none(),
                "{c} should not be destructive: {:?}",
                cmd(c)
            );
        }
    }

    #[test]
    fn a_line_continuation_does_not_hide_the_flag() {
        for c in [
            "git reset \\\n  --hard HEAD~3",
            "git push origin main \\\n  --force",
            "rsync -a \\\n  --delete src/ dst/",
            "kubectl \\\n  delete ns prod",
            "git clean \\\r\n -fd",
        ] {
            assert!(cmd(c).is_some(), "{c:?} should be destructive");
        }
    }

    #[test]
    fn quoted_text_is_data_unless_the_shell_runs_it() {
        for c in [
            "rg \"truncate\" src",
            "grep -rn 'unlink' .",
            "git commit -m \"rm dead helper\"",
            "git commit -m 'drop the old table; rm temp files'",
            "grep -rn \"shutil.rmtree\" .",
            "echo \"kubectl delete ns prod\"",
            "rg -n 'git reset --hard' docs",
        ] {
            assert!(
                cmd(c).is_none(),
                "{c} should not be destructive: {:?}",
                cmd(c)
            );
        }
        for c in [
            "sh -c 'rm -rf build'",
            "bash -lc \"git clean -fdx\"",
            "eval \"rm -rf x\"",
            "ssh host 'rm -rf /tmp/x'",
            "echo \"$(rm -rf x)\"",
            "\"rm\" -rf x",
            "rm \"my file.txt\"",
            "find . -exec sh -c 'rm \"$1\"' _ {} \\;",
            "watch 'docker rm -f web'",
        ] {
            assert!(cmd(c).is_some(), "{c} should be destructive");
        }
    }

    #[test]
    fn reason_names_the_segment() {
        assert_eq!(
            cmd("cd x && rm -f /tmp/repro.py").as_deref(),
            Some("`rm -f /tmp/repro.py` deletes files")
        );
        assert_eq!(
            cmd("rm   -f  a").as_deref(),
            Some("`rm -f a` deletes files")
        );
        let long = format!("rm {}", "a".repeat(100));
        assert_eq!(
            cmd(&long),
            Some(format!("`{}...` deletes files", &long[..80]))
        );
        // A reason that names no program keeps its own text.
        assert_eq!(
            cmd("python3 -c \"import shutil; shutil.rmtree('b')\"").as_deref(),
            Some("`shutil.rmtree` deletes files")
        );
    }

    #[test]
    fn flags_more_deletion_vocabulary_in_tool_names() {
        for n in [
            "rimraf",
            "shred_file",
            "prune_branches",
            "uninstall_package",
            "terminate_instance",
            "nukeEnv",
            "obliterate",
            "undeploy",
            "git_force_push",
            "mcp__git__push-force",
        ] {
            let c = ToolCall {
                id: "x".into(),
                name: n.into(),
                arguments: "{}".into(),
            };
            assert!(reason(&c).is_some(), "{n}");
        }
        for n in [
            "read_file",
            "write_file",
            "list_files",
            "push_branch",
            "force_refresh",
        ] {
            let c = ToolCall {
                id: "x".into(),
                name: n.into(),
                arguments: "{}".into(),
            };
            assert!(reason(&c).is_none(), "{n}");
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
        // camelCase and joined words
        assert!(reason(&t("fs__deleteFile")).is_some());
        assert!(reason(&t("removeDirectory")).is_some());
        assert!(reason(&t("db__dropTable")).is_some());
        assert!(reason(&t("deletefile")).is_some());
        assert!(reason(&t("kill_process")).is_some());
        assert!(reason(&t("readFile")).is_none());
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
