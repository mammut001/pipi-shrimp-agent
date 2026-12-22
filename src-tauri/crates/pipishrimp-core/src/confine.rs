//! Refusal of commands that search outside the working folder in unattended runs.
//!
//! A headless run or a worker has nobody to ask. Searching the home directory or the
//! filesystem root, or downloading or installing the project's own package, reads a copy of
//! the project that is not the working folder; such commands are refused with [`REFUSAL`].
//! Like [`crate::destructive`], the check is best-effort: it reads the command text and never
//! runs it.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// The message fed back to the model for a refused command.
pub const REFUSAL: &str =
    "Refused: search inside the working folder; there is no other copy of this project to look at.";

/// What a command is checked against.
pub struct Ctx<'a> {
    /// The session's project folder.
    pub work_dir: Option<&'a Path>,
    /// The user's home directory.
    pub home: Option<&'a Path>,
    /// Normalized names of the project's own packages (see [`project_names`]).
    pub project_names: &'a [String],
    /// Where the command starts (the call's `cwd` inside the folder), when not the folder.
    pub cwd: Option<&'a Path>,
}

/// [`REFUSAL`] when the shell command searches outside the working folder or fetches the
/// project itself, else `None`.
pub fn refusal(command: &str, ctx: &Ctx) -> Option<&'static str> {
    let commands = simple_commands(command);
    // After a `cd`, a relative `..` no longer starts from a known folder: leave it alone.
    let cd = commands.iter().any(|w| {
        w.first()
            .is_some_and(|p| matches!(p.as_str(), "cd" | "pushd"))
    });
    commands
        .iter()
        .any(|words| simple_refused(words, ctx, cd))
        .then_some(REFUSAL)
}

/// Normalized names of the project in `dir`, from `pyproject.toml`, `setup.cfg` and `setup.py`.
pub fn project_names(dir: &Path) -> Vec<String> {
    let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap_or_default();
    let mut names = ini_names(&read("pyproject.toml"), &["project", "tool.poetry"]);
    names.extend(ini_names(&read("setup.cfg"), &["metadata"]));
    names.extend(setup_py_names(&read("setup.py")));
    let mut out: Vec<String> = names
        .iter()
        .map(|n| normalize(n))
        .filter(|n| !n.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Commands that run another command; the real program may follow their own options.
const WRAPPERS: &[&str] = &["sudo", "env", "timeout", "nice", "xargs", "command", "time"];

/// Splits a script into simple commands, each a list of words with quotes removed.
/// Separators (`; & | ( ) ` and newline) count only outside quotes.
fn simple_commands(script: &str) -> Vec<Vec<String>> {
    fn push(word: &mut Option<String>, c: char) {
        word.get_or_insert_with(String::new).push(c);
    }
    fn end_word(words: &mut Vec<String>, word: &mut Option<String>) {
        if let Some(w) = word.take() {
            words.push(w);
        }
    }
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = script.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            // Inside double quotes a backslash escapes only a few characters.
            Some('"') if c == '\\' => match chars.clone().next() {
                Some(n @ ('"' | '\\' | '$' | '`')) => {
                    chars.next();
                    push(&mut word, n);
                }
                _ => push(&mut word, c),
            },
            Some(_) => push(&mut word, c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    word.get_or_insert_with(String::new);
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        push(&mut word, n);
                    }
                }
                ' ' | '\t' | '\r' => end_word(&mut words, &mut word),
                ';' | '&' | '|' | '(' | ')' | '`' | '\n' => {
                    end_word(&mut words, &mut word);
                    if !words.is_empty() {
                        commands.push(std::mem::take(&mut words));
                    }
                }
                _ => push(&mut word, c),
            },
        }
    }
    end_word(&mut words, &mut word);
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn is_flag(word: &str) -> bool {
    word.starts_with('-')
}

/// `NAME=value` (an environment assignment before a command).
fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

fn simple_refused(words: &[String], ctx: &Ctx, cd: bool) -> bool {
    let mut i = 0;
    let mut wrapped = false;
    while let Some(w) = words.get(i) {
        if is_assignment(w) {
            i += 1;
        } else if WRAPPERS.contains(&base(w)) {
            wrapped = true;
            i += 1;
        } else {
            break;
        }
    }
    if i >= words.len() {
        return false;
    }
    // After a wrapper its options may precede the real program: `sudo -u root find / ...`.
    let last = if wrapped { words.len() } else { i + 1 };
    (i..last).any(|start| program_refused(&words[start..], ctx, cd))
}

/// `words[0]` is the program.
fn program_refused(words: &[String], ctx: &Ctx, cd: bool) -> bool {
    let args = &words[1..];
    match base(&words[0]) {
        "find" => find_refused(args, ctx, cd),
        "grep" | "egrep" => {
            args.iter().any(|w| is_recursive(w))
                && search_paths(args, GREP_VALUE_FLAGS)
                    .iter()
                    .any(|w| wide(w, ctx, cd))
        }
        "rg" => search_paths(args, RG_VALUE_FLAGS)
            .iter()
            .any(|w| wide(w, ctx, cd)),
        "bash" | "sh" | "zsh" => shell_script(words).is_some_and(|s| refusal(s, ctx).is_some()),
        _ => pip_refused(words, ctx),
    }
}

/// grep options whose value is the next word.
const GREP_VALUE_FLAGS: &[&str] = &[
    "-e",
    "-f",
    "-m",
    "-A",
    "-B",
    "-C",
    "-d",
    "-D",
    "--regexp",
    "--file",
    "--max-count",
    "--after-context",
    "--before-context",
    "--context",
    "--devices",
    "--directories",
    "--include",
    "--exclude",
    "--exclude-from",
    "--exclude-dir",
    "--label",
    "--binary-files",
];
/// rg options whose value is the next word.
const RG_VALUE_FLAGS: &[&str] = &[
    "-e",
    "-f",
    "-g",
    "-t",
    "-T",
    "-m",
    "-A",
    "-B",
    "-C",
    "-j",
    "-M",
    "-E",
    "-r",
    "--glob",
    "--type",
    "--type-not",
    "--type-add",
    "--type-clear",
    "--max-count",
    "--regexp",
    "--file",
    "--iglob",
    "--ignore-file",
    "--max-depth",
    "--max-columns",
    "--max-filesize",
    "--context",
    "--after-context",
    "--before-context",
    "--encoding",
    "--threads",
    "--replace",
    "--pre",
    "--pre-glob",
    "--sort",
    "--sortr",
    "--color",
    "--colors",
    "--engine",
    "--field-context-separator",
    "--field-match-separator",
    "--context-separator",
    "--path-separator",
];

/// The path operands of a grep/rg command: positional words other than option values and the
/// pattern (the first positional, unless `-e`/`-f`/`--regexp`/`--file` gave the pattern).
fn search_paths<'a>(args: &'a [String], value_flags: &[&str]) -> Vec<&'a str> {
    let mut positional = Vec::new();
    let mut pattern_given = false;
    let mut skip = false;
    let mut opts_ended = false;
    for w in args {
        if skip {
            skip = false;
            continue;
        }
        if !opts_ended && w == "--" {
            opts_ended = true;
            continue;
        }
        if !opts_ended && is_flag(w) {
            // `rg --files` lists files: it takes no pattern, every positional is a path.
            if matches!(w.as_str(), "--regexp" | "--file" | "--files")
                || w.starts_with("-e")
                || w.starts_with("-f")
                || w.starts_with("--regexp=")
                || w.starts_with("--file=")
            {
                pattern_given = true;
            }
            skip = value_flags.contains(&w.as_str());
            continue;
        }
        positional.push(w.as_str());
    }
    if !pattern_given && !positional.is_empty() {
        positional.remove(0);
    }
    positional
}

fn find_refused(args: &[String], ctx: &Ctx, cd: bool) -> bool {
    // `-maxdepth N` with N <= 3 keeps the search shallow enough.
    if args
        .windows(2)
        .any(|p| p[0] == "-maxdepth" && matches!(p[1].parse::<u32>(), Ok(n) if n <= 3))
    {
        return false;
    }
    // `-H`, `-L`, `-P` may come before the start paths; the start paths are the words before
    // the first test, action or operator.
    let args = &args[args
        .iter()
        .position(|w| !matches!(w.as_str(), "-H" | "-L" | "-P"))
        .unwrap_or(args.len())..];
    let starts = args
        .iter()
        .position(|w| w.starts_with(['-', '(', '!']))
        .unwrap_or(args.len());
    args[..starts].iter().any(|p| wide(p, ctx, cd))
}

/// `-r`, `-R`, `-rl`, `--recursive`.
fn is_recursive(word: &str) -> bool {
    word == "--recursive"
        || (is_flag(word)
            && !word.starts_with("--")
            && word.chars().skip(1).any(|c| c == 'r' || c == 'R'))
}

/// A path that reaches well beyond the working folder: the filesystem root, the home
/// directory, a parent directory, or an ancestor of the working folder.
fn wide(path: &str, ctx: &Ctx, cd: bool) -> bool {
    let trimmed = path.trim_end_matches('/');
    if path == "/*" || (path.starts_with('/') && trimmed.is_empty()) {
        return true;
    }
    // `..`, `../..`: wide only when it leaves the working folder from where the command starts.
    if !trimmed.is_empty() && trimmed.split('/').all(|part| part == "..") {
        if cd {
            return false;
        }
        let Some(work) = ctx.work_dir else {
            return true;
        };
        let work = lexical(work);
        let mut at = ctx.cwd.map(lexical).unwrap_or_else(|| work.clone());
        for _ in trimmed.split('/') {
            if !at.pop() {
                break;
            }
        }
        return !at.starts_with(&work);
    }
    // `~/x`, `$HOME/x`: compare the expanded path.
    let expanded = ctx.home.and_then(|home| {
        ["~/", "$HOME/", "${HOME}/"]
            .iter()
            .find_map(|pre| path.strip_prefix(pre))
            .map(|rest| home.join(rest))
    });
    let p = expanded.as_deref().unwrap_or(Path::new(path));
    // `/Users/me/proj/../..`, `src/../../..`: compare where the path really goes. A relative path
    // is resolved from where the command starts (unknown after a `cd`).
    let resolved;
    let p = if p.components().any(|c| c == Component::ParentDir) {
        let absolute = if p.is_absolute() {
            Some(p.to_path_buf())
        } else if cd {
            None
        } else {
            ctx.cwd.or(ctx.work_dir).map(|d| d.join(p))
        };
        match absolute {
            Some(a) => {
                resolved = lexical(&a);
                if resolved.parent().is_none() {
                    return true;
                }
                resolved.as_path()
            }
            None => p,
        }
    } else {
        p
    };
    // Inside the working folder (also when the folder is under home): never wide.
    if ctx
        .work_dir
        .is_some_and(|work| p.is_absolute() && p.starts_with(work))
    {
        return false;
    }
    if matches!(trimmed, "~" | "$HOME" | "${HOME}") || ctx.home.is_some_and(|home| p == home) {
        return true;
    }
    match ctx.work_dir {
        Some(work) => p.is_absolute() && work != p && work.starts_with(p),
        None => false,
    }
}

/// `a/b/../c` -> `a/c` without touching the filesystem (the path may not exist).
fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The script of `bash -c "<script>"` (any shell option whose letters include `c`).
fn shell_script(words: &[String]) -> Option<&str> {
    if !matches!(base(&words[0]), "bash" | "sh" | "zsh") {
        return None;
    }
    let args = &words[1..];
    let c_at = args
        .iter()
        .position(|w| is_flag(w) && !w.starts_with("--") && w.chars().skip(1).any(|c| c == 'c'))?;
    args.get(c_at + 1).map(String::as_str)
}

/// `pip download ...`, and `pip install` of the project's own package.
fn pip_refused(words: &[String], ctx: &Ctx) -> bool {
    let prog = base(&words[0]);
    let args: &[String] = if matches!(prog, "pip" | "pip3") {
        &words[1..]
    } else if prog == "uv" && words.get(1).map(String::as_str) == Some("pip") {
        &words[2..]
    } else if prog.starts_with("python") {
        match words.iter().position(|w| w.as_str() == "-m") {
            Some(m) if words.get(m + 1).map(String::as_str) == Some("pip") => &words[m + 2..],
            _ => return false,
        }
    } else {
        return false;
    };
    let Some(at) = args
        .iter()
        .position(|w| matches!(w.as_str(), "download" | "install"))
    else {
        return false;
    };
    if args[at] == "download" {
        return true;
    }
    args[at + 1..]
        .iter()
        .filter(|w| !is_flag(w))
        .any(|w| is_project(w, ctx))
}

fn is_project(word: &str, ctx: &Ctx) -> bool {
    let name = normalize(word);
    !name.is_empty() && ctx.project_names.iter().any(|p| normalize(p) == name)
}

/// The PEP 503 form of a requirement or project name: `My_Pkg[extra]>=1` -> `my-pkg`.
fn normalize(name: &str) -> String {
    name.trim()
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '[' | '=' | '<' | '>' | '!' | '~' | ';' | '@')
        })
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| match c {
            '_' | '.' => '-',
            _ => c.to_ascii_lowercase(),
        })
        .collect()
}

/// The `name = ...` values under one of `sections` (`[section]` headers).
fn ini_names(text: &str, sections: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix('[') {
            inside =
                sections.contains(&header.trim_matches(|c: char| c == '[' || c == ']' || c == ' '));
        } else if inside {
            out.extend(name_value(line));
        }
    }
    out
}

/// The value of a `name = ...` line: quoted (`"x"`, `'x'`) or bare, as in setup.cfg.
fn name_value(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix("name")?
        .trim_start()
        .strip_prefix('=')?
        .trim();
    let value = match rest.chars().next()? {
        quote @ ('"' | '\'') => {
            let inner = &rest[1..];
            &inner[..inner.find(quote)?]
        }
        _ => rest,
    };
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// `name="..."` or `name='...'` in a setup.py.
fn setup_py_names(text: &str) -> Vec<String> {
    let Ok(re) = regex::Regex::new(r#"(?:^|[\s(,])name\s*=\s*["']([^"']+)["']"#) else {
        return Vec::new();
    };
    re.captures_iter(text).map(|c| c[1].to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";
    const WORK: &str = "/Users/me/proj";

    fn refused(command: &str, names: &[&str]) -> bool {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let ctx = Ctx {
            work_dir: Some(Path::new(WORK)),
            home: Some(Path::new(HOME)),
            project_names: &names,
            cwd: None,
        };
        refusal(command, &ctx).is_some()
    }

    #[test]
    fn refusal_message_is_the_constant() {
        let ctx = Ctx {
            work_dir: Some(Path::new(WORK)),
            home: Some(Path::new(HOME)),
            project_names: &[],
            cwd: None,
        };
        assert_eq!(refusal("find / -name x", &ctx), Some(REFUSAL));
        assert_eq!(refusal("ls", &ctx), None);
    }

    #[test]
    fn find_from_a_wide_start_path_is_refused() {
        for c in [
            "find / -name x",
            "find /* -name x",
            "find ~ -name x",
            "find ~/ -type f",
            "find $HOME -name x",
            "find ${HOME} -name x",
            "find \"$HOME\" -name x",
            "find /Users/me -name x",
            "find /Users -name x",
            "find .. -name x",
            "find ../.. -name x",
            "find \"/\" -name x",
            "find / -maxdepth 4 -name x",
            "find -L / -name x",
            "find ~/ -name x",
            "find $HOME/ -name x",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
    }

    #[test]
    fn find_inside_the_folder_or_shallow_is_allowed() {
        for c in [
            "find . -name x",
            "find src -name x",
            "find -name x",
            "find / -maxdepth 2 -name x",
            "find / -maxdepth 3 -type f",
            "find /Users/me/proj/src -name x",
            "find /Users/me/proj -name x",
            "find /usr/local -name x",
            "find ~/proj/src -name x",
            "find -L . -name x",
            "find . -name x && find /tmp -name y",
        ] {
            assert!(!refused(c, &[]), "{c} should be allowed");
        }
    }

    #[test]
    fn wide_paths_need_a_working_folder_to_be_ancestors() {
        let ctx = Ctx {
            work_dir: None,
            home: None,
            project_names: &[],
            cwd: None,
        };
        assert!(refusal("find /Users -name x", &ctx).is_none());
        assert!(refusal("find / -name x", &ctx).is_some());
    }

    #[test]
    fn a_pattern_or_option_value_is_not_a_path() {
        for c in [
            "grep -rn '$HOME' src",
            "grep -rn / src",
            "grep -r -e .. src",
            "grep -rn -A 3 .. src",
            "grep -rn --exclude-dir target '..' src",
            "grep -rn --include '*.rs' '..' src",
            "grep -rn --include '*.py' '/' src",
            "grep -rn --context 2 '..' src",
            "rg --after-context 2 '..' src",
            "rg -tperl '..' src",
            "rg -g '..' pattern src",
            "rg / src",
            "rg -n '~' .",
            "grep -rn -- -foo src",
        ] {
            assert!(!refused(c, &[]), "{c} should be allowed");
        }
        for c in [
            "grep -rn -e foo /",
            "rg -e foo ~",
            "grep -r foo /",
            "grep -rn -efoo /",
            "rg -efoo ~",
            "grep -rn -fpatterns.txt /",
            "grep -rn -- -foo /",
            "rg -- -foo ~",
            "grep -rn --exclude-dir target foo /",
            "grep -rn --include '*.rs' foo /",
            "rg --after-context 2 foo /",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
    }

    #[test]
    fn parent_paths_count_from_where_the_command_starts() {
        let names: Vec<String> = vec![];
        let sub = Path::new("/Users/me/proj/src");
        let ctx = Ctx {
            work_dir: Some(Path::new(WORK)),
            home: Some(Path::new(HOME)),
            project_names: &names,
            cwd: Some(sub),
        };
        // From proj/src, `..` is the project itself; `../..` leaves it.
        assert!(refusal("find .. -name x", &ctx).is_none());
        assert!(refusal("find ../.. -name x", &ctx).is_some());
        // After a `cd`, the start is unknown: not refused on `..`.
        assert!(!refused("cd src && grep -rn foo ..", &[]));
        // A path inside the folder, under home, is never wide.
        assert!(!refused("grep -rn foo ~/proj", &[]));
        // Unnormalized cwd (`.`, `src/.`, `src/..`) must not fool the `..` pop loop.
        for (cwd, command, expected) in [
            ("/Users/me/proj/.", "find .. -name x", true),
            ("/Users/me/proj/.", "rg foo ..", true),
            ("/Users/me/proj/.", "grep -rn foo ..", true),
            ("/Users/me/proj/src/.", "find ../.. -name x", true),
            ("/Users/me/proj/src/..", "find .. -name x", true),
            ("/Users/me/proj/src/.", "find .. -name x", false),
        ] {
            let ctx = Ctx {
                work_dir: Some(Path::new(WORK)),
                home: Some(Path::new(HOME)),
                project_names: &names,
                cwd: Some(Path::new(cwd)),
            };
            assert_eq!(
                refusal(command, &ctx).is_some(),
                expected,
                "cwd={cwd} command={command}"
            );
        }
    }

    #[test]
    fn grep_recursive_over_a_wide_path_is_refused() {
        for c in [
            "grep -r foo /",
            "grep -rn foo ~",
            "grep -R foo ../..",
            "grep --recursive foo $HOME",
            "grep -rl foo /Users",
            "grep -rl foo 2>/dev/null /",
            "egrep -rn foo ${HOME}",
            "rg foo /",
            "rg foo ~",
            "rg -n foo ..",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
    }

    #[test]
    fn listing_files_and_climbing_out_with_dotdot_are_refused() {
        for c in [
            "rg --files ~",
            "rg --files /",
            "rg --files -g '*.py' $HOME",
            "rg foo /Users/me/proj/../..",
            "grep -rn foo /Users/me/proj/../../..",
            "rg foo src/../../..",
            "find /Users/me/proj/.. -name x",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
        for c in [
            "rg --files",
            "rg --files src",
            "rg foo src/../tests",
            "rg foo /Users/me/proj/src/../tests",
        ] {
            assert!(!refused(c, &[]), "{c} should be allowed");
        }
    }

    #[test]
    fn grep_and_rg_inside_the_folder_are_allowed() {
        for c in [
            "grep -rn foo src",
            "grep -rn foo .",
            "grep foo /etc/hosts",
            "grep -r foo",
            "rg foo",
            "rg foo src",
            "rg foo /usr/local",
        ] {
            assert!(!refused(c, &[]), "{c} should be allowed");
        }
    }

    #[test]
    fn pip_download_and_project_install_are_refused() {
        let names = ["my-pkg"];
        for c in [
            "pip download requests",
            "pip3 download requests",
            "python -m pip download requests",
            "uv pip download requests",
            "pip install my_pkg",
            "pip install My-Pkg==1.0",
            "pip install 'my-pkg[dev]>=1'",
            "uv pip install my-pkg",
            "python3 -m pip install my_pkg",
            "pip -q install my-pkg",
        ] {
            assert!(refused(c, &names), "{c} should be refused");
        }
    }

    #[test]
    fn pip_install_of_other_packages_is_allowed() {
        let names = ["my-pkg"];
        for c in [
            "pip install -e .",
            "pip install pytest",
            "pip install -r requirements.txt",
            "pip install my-pkg-extras",
            "pip list",
            "uv pip install pytest",
            "python -m pytest -q",
        ] {
            assert!(!refused(c, &names), "{c} should be allowed");
        }
        // Without a project there is no name to match.
        assert!(!refused("pip install my-pkg", &[]));
    }

    #[test]
    fn wrappers_and_shell_scripts_are_looked_through() {
        for c in [
            "sudo -u root find / -name x",
            "timeout 5 grep -r x /",
            "xargs grep -r x ~",
            "FOO=1 find / -name x",
            "time find / -name x",
            "bash -c \"find / -name x\"",
            "bash -lc 'find ~ -name x'",
            "bash -o pipefail -c \"rg foo /\"",
            "zsh -c \"rg foo /\"",
            "sh -c \"pip download x\"",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
        for c in [
            "sh -c \"echo find / -name x\"",
            "bash -c \"cargo test\"",
            "bash script.sh",
            "sudo ls /root",
        ] {
            assert!(!refused(c, &[]), "{c} should be allowed");
        }
    }

    #[test]
    fn separators_outside_quotes_split_commands() {
        for c in [
            "echo hi; find / -name x",
            "echo hi\nfind / -name x",
            "true || find ~ -name x",
            "cd x && find / -name y",
            "ls | xargs grep -r x /",
        ] {
            assert!(refused(c, &[]), "{c} should be refused");
        }
        // Quoted text is an argument, not a command.
        assert!(!refused("echo \"find / -name x\"", &[]));
        assert!(!refused("echo 'a; find / -name x'", &[]));
    }

    #[test]
    fn tokenizer_removes_quotes_and_keeps_separators_inside_them() {
        assert_eq!(
            format!("{:?}", simple_commands("echo 'a b' \"c;d\" | ls")),
            r#"[["echo", "a b", "c;d"], ["ls"]]"#
        );
        assert_eq!(
            format!("{:?}", simple_commands(r#""grep" -r "a\"b" /"#)),
            r#"[["grep", "-r", "a\"b", "/"]]"#
        );
    }

    #[test]
    fn project_names_reads_the_manifests() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[build-system]\nname = \"ignored\"\n\n[project]\nname = \"My_Pkg\"\nversion = \"1\"\n\n[tool.ruff]\nname = \"x\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("setup.cfg"),
            "[metadata]\nname = other.lib\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("setup.py"),
            "from setuptools import setup\nsetup(\n    name='setup-pkg',\n    author_name=\"nope\",\n)\n",
        )
        .unwrap();
        assert_eq!(
            project_names(dir.path()),
            vec!["my-pkg", "other-lib", "setup-pkg"]
        );
        assert!(project_names(&dir.path().join("missing")).is_empty());
    }

    #[test]
    fn poetry_name_is_read_from_its_section() {
        assert_eq!(
            ini_names(
                "[tool.poetry]\nname = \"poetic\"\n[tool.other]\nname = \"no\"\n",
                &["project", "tool.poetry"]
            ),
            vec!["poetic"]
        );
    }
}
