//! Keeps a command of the agent from killing pipishrimp itself. `pkill -f <text>` also matches
//! our own command line when the prompt or `--accept` contains that text, and procps on Linux
//! (unlike macOS) does not leave the ancestors of `pkill` out.

use regex::RegexBuilder;

/// How deep `$(...)` and `sh -c` scripts are followed.
const MAX_DEPTH: usize = 8;

/// One simple command of a script.
#[derive(Default)]
struct Simple {
    words: Vec<Word>,
    /// Its output is piped into the next command.
    piped: bool,
}

#[derive(Default)]
struct Word {
    /// Quotes removed; variables and substitutions stay as written.
    text: String,
    /// Holds a variable or a substitution, so its value is unknown here.
    dynamic: bool,
    substitutions: Vec<Vec<Simple>>,
}

/// The command lines of this process (first) and of its ancestors. Linux only: empty elsewhere.
pub(crate) fn own_command_lines() -> Vec<String> {
    let mut lines = Vec::new();
    if !cfg!(target_os = "linux") {
        return lines;
    }
    let mut pid = std::process::id();
    while pid > 0 && lines.len() < 64 {
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            break;
        };
        let line = String::from_utf8_lossy(&raw).replace('\0', " ");
        lines.push(line.trim_end().to_string());
        // `pid (comm) state ppid ...`; comm may itself contain spaces and parentheses.
        pid = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let after = &stat[stat.rfind(')')? + 1..];
                after.split_whitespace().nth(1)?.parse().ok()
            })
            .unwrap_or(0);
    }
    lines
}

/// Why `command` must not run: it would kill one of `processes` (our own command line first,
/// then the ancestors'). `None` also when the command cannot be parsed.
pub(crate) fn refusal(command: &str, processes: &[String]) -> Option<String> {
    if processes.is_empty() {
        return None;
    }
    judge_script(&parse_script(command, 0)?, false, processes, 0)
}

fn judge_script(
    script: &[Simple],
    into_kill: bool,
    processes: &[String],
    depth: usize,
) -> Option<String> {
    for (index, simple) in script.iter().enumerate() {
        let program = program(&simple.words);
        let kills = program.is_some_and(|(name, args)| is_kill(name, args));
        for substitution in simple.words.iter().flat_map(|w| &w.substitutions) {
            let found = judge_script(substitution, into_kill || kills, processes, depth);
            if found.is_some() {
                return found;
            }
        }
        let Some((name, args)) = program else {
            continue;
        };
        let found = match name {
            "pkill" => judge_match("pkill", args, processes),
            "pgrep" if into_kill || piped_to_kill(script, index) => {
                judge_match("pgrep", args, processes)
            }
            "bash" | "sh" | "zsh" if depth < MAX_DEPTH => args
                .iter()
                .position(|a| a.text.starts_with('-') && a.text.ends_with('c'))
                .and_then(|flag| args.get(flag + 1))
                .and_then(|inner| parse_script(&inner.text, 0))
                .and_then(|inner| judge_script(&inner, into_kill, processes, depth + 1)),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The program a simple command runs and its arguments, looking past keywords, assignments
/// and wrappers such as `sudo` and `timeout`.
fn program(words: &[Word]) -> Option<(&str, &[Word])> {
    let mut at = words.iter().position(|w| {
        let keyword = matches!(
            w.text.as_str(),
            "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{" | "time"
        );
        let assignment = w.text.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        });
        !keyword && !assignment
    })?;
    if matches!(
        base(&words[at].text),
        "sudo" | "doas" | "timeout" | "nohup" | "env" | "exec" | "command" | "nice" | "setsid"
    ) {
        at += words[at..].iter().position(|w| {
            matches!(
                base(&w.text),
                "pkill" | "pgrep" | "kill" | "xargs" | "bash" | "sh" | "zsh"
            )
        })?;
    }
    Some((base(&words[at].text), &words[at + 1..]))
}

fn is_kill(name: &str, args: &[Word]) -> bool {
    name == "kill" || (name == "xargs" && args.iter().any(|a| base(&a.text) == "kill"))
}

/// Whether the output of `script[index]` reaches `xargs kill`. A `grep` on the way may well
/// drop our process, so that is not judged.
fn piped_to_kill(script: &[Simple], index: usize) -> bool {
    let mut at = index;
    while script[at].piped {
        at += 1;
        let Some((name, args)) = script.get(at).and_then(|s| program(&s.words)) else {
            return false;
        };
        if name == "grep" {
            return false;
        }
        if name == "xargs" && is_kill(name, args) {
            return true;
        }
    }
    false
}

fn is_signal(option: &str) -> bool {
    const NAMES: &str = " HUP INT QUIT ILL TRAP ABRT IOT BUS FPE KILL USR1 SEGV USR2 PIPE ALRM \
        TERM STKFLT CHLD CONT STOP TSTP TTIN TTOU URG XCPU XFSZ VTALRM PROF WINCH IO POLL PWR SYS ";
    let name = option.strip_prefix("SIG").unwrap_or(option);
    !name.is_empty()
        && (name.chars().all(|c| c.is_ascii_digit()) || NAMES.contains(&format!(" {name} ")))
}

/// Judge the arguments of `pkill` or `pgrep`.
fn judge_match(tool: &str, args: &[Word], processes: &[String]) -> Option<String> {
    let (mut full, mut exact, mut ignore_case, mut options_done) = (false, false, false, false);
    let mut pattern: Option<&Word> = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.text.as_str();
        if options_done || text.len() < 2 || !text.starts_with('-') {
            pattern = pattern.or(Some(arg));
        } else if text == "--" {
            options_done = true;
        } else if let Some(long) = text.strip_prefix("--") {
            match long.split('=').next().unwrap_or(long) {
                "full" => full = true,
                "exact" => exact = true,
                "ignore-case" => ignore_case = true,
                // Both keep the match away from us.
                "ignore-ancestors" | "parent" => return None,
                "signal" | "delimiter" | "pidfile" | "pgroup" | "group" | "session"
                | "terminal" | "euid" | "uid" | "runstates" | "older" | "ns" | "nslist"
                | "cgroup" | "env" | "queue"
                    if !long.contains('=') =>
                {
                    args.next();
                }
                _ => {}
            }
        } else if !is_signal(&text[1..]) {
            for (at, flag) in text.char_indices().skip(1) {
                match flag {
                    'f' => full = true,
                    'x' => exact = true,
                    'i' => ignore_case = true,
                    'A' | 'P' => return None,
                    'd' | 'F' | 'g' | 'G' | 's' | 't' | 'u' | 'U' | 'r' | 'q' | 'O' => {
                        // The value is the rest of this word, or else the next one.
                        if at + 1 == text.len() {
                            args.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    let pattern = pattern.filter(|p| !p.dynamic && !p.text.is_empty())?;
    let source = if exact {
        format!("^(?:{})$", pattern.text)
    } else {
        pattern.text.clone()
    };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(ignore_case)
        .build()
        .ok();
    let matches = |line: &str| match &regex {
        Some(regex) => regex.is_match(line),
        None if exact => line == pattern.text,
        None => line.contains(&pattern.text),
    };
    let hit = if full {
        processes.iter().any(|line| matches(line))
    } else {
        // Without -f only the process name is compared, which Linux cuts to 15 characters.
        let argv0 = processes[0].split(' ').next().unwrap_or_default();
        matches(&base(argv0).chars().take(15).collect::<String>())
    };
    hit.then(|| {
        let option = if full { " -f" } else { "" };
        format!(
            "Not run: the pattern `{}` of `{tool}{option}` also matches pipishrimp itself (or a \
             process it runs under), so this command would end the session. Start a server with \
             `server & pid=$!` and stop it with `kill $pid`, or kill it by port \
             (`fuser -k 8000/tcp`).",
            pattern.text
        )
    })
}

#[derive(Default)]
struct Parser {
    script: Vec<Simple>,
    simple: Simple,
    word: Option<Word>,
    /// The next word is the target of a redirection, not an argument.
    redirected: bool,
}

impl Parser {
    fn word(&mut self) -> &mut Word {
        self.word.get_or_insert_with(Word::default)
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            if std::mem::take(&mut self.redirected) && word.substitutions.is_empty() {
                return;
            }
            self.simple.words.push(word);
        }
    }

    fn end_simple(&mut self, piped: bool) {
        self.end_word();
        self.redirected = false;
        if !self.simple.words.is_empty() {
            self.simple.piped = piped;
            self.script.push(std::mem::take(&mut self.simple));
        } else if piped {
            // `( ... ) |`: the pipe belongs to the command that closed the group.
            if let Some(last) = self.script.last_mut() {
                last.piped = true;
            }
        }
    }
}

/// Split a shell script into its simple commands. `None` when it cannot be parsed.
fn parse_script(script: &str, depth: usize) -> Option<Vec<Simple>> {
    let chars: Vec<char> = script.chars().collect();
    parse_until(&chars, &mut 0, false, depth)
}

/// Parse to the end of `chars`, or to the `)` closing a `$(` when `substitution` is set.
fn parse_until(
    chars: &[char],
    at: &mut usize,
    substitution: bool,
    depth: usize,
) -> Option<Vec<Simple>> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut p = Parser::default();
    let mut groups = 0usize;
    let mut double_quoted = false;
    // Delimiters of here-documents whose text starts on the next line.
    let mut heredocs: Vec<String> = Vec::new();
    while let Some(&c) = chars.get(*at) {
        *at += 1;
        let next = chars.get(*at).copied();
        match c {
            '\\' => {
                let escaped = next?;
                *at += 1;
                if escaped != '\n' {
                    if double_quoted && !matches!(escaped, '"' | '\\' | '$' | '`') {
                        p.word().text.push('\\');
                    }
                    p.word().text.push(escaped);
                }
            }
            '"' => {
                double_quoted = !double_quoted;
                p.word();
            }
            '$' if next == Some('(') => {
                let start = *at - 1;
                *at += 1;
                let inner = parse_until(chars, at, true, depth + 1)?;
                let word = p.word();
                word.text.extend(&chars[start..*at]);
                word.dynamic = true;
                word.substitutions.push(inner);
            }
            '`' => {
                let start = *at;
                while *chars.get(*at)? != '`' {
                    *at += if chars[*at] == '\\' { 2 } else { 1 };
                }
                let source: String = chars[start..*at].iter().collect();
                *at += 1;
                let inner = parse_script(&source, depth + 1)?;
                let word = p.word();
                word.text.extend(&chars[start - 1..*at]);
                word.dynamic = true;
                word.substitutions.push(inner);
            }
            '$' => {
                let word = p.word();
                word.text.push('$');
                // A `$` that ends a pattern is the regex anchor, not a variable.
                word.dynamic |=
                    next.is_some_and(|n| n.is_alphanumeric() || "_{?@*#!$-".contains(n));
            }
            _ if double_quoted => p.word().text.push(c),
            '\'' => {
                p.word();
                loop {
                    let quoted = *chars.get(*at)?;
                    *at += 1;
                    if quoted == '\'' {
                        break;
                    }
                    p.word().text.push(quoted);
                }
            }
            '#' if p.word.is_none() => {
                while chars.get(*at).is_some_and(|&c| c != '\n') {
                    *at += 1;
                }
            }
            ' ' | '\t' | '\r' => p.end_word(),
            '\n' => {
                p.end_simple(false);
                for delimiter in heredocs.drain(..) {
                    while *at < chars.len() {
                        let start = *at;
                        while chars.get(*at).is_some_and(|&c| c != '\n') {
                            *at += 1;
                        }
                        let line: String = chars[start..*at].iter().collect();
                        *at += usize::from(*at < chars.len());
                        if line.trim_start_matches('\t') == delimiter {
                            break;
                        }
                    }
                }
            }
            '<' if next == Some('<') && chars.get(*at + 1) != Some(&'<') => {
                p.end_word();
                *at += 1;
                *at += usize::from(chars.get(*at) == Some(&'-'));
                while matches!(chars.get(*at), Some(' ' | '\t')) {
                    *at += 1;
                }
                let mut delimiter = String::new();
                while let Some(&d) = chars.get(*at) {
                    if " \t\n;&|<>()".contains(d) {
                        break;
                    }
                    if !matches!(d, '\'' | '"' | '\\') {
                        delimiter.push(d);
                    }
                    *at += 1;
                }
                heredocs.push(delimiter);
            }
            '<' | '>' => {
                // `2>file`: the digits are part of the redirection.
                if p.word
                    .as_ref()
                    .is_some_and(|w| w.text.chars().all(|c| c.is_ascii_digit()))
                {
                    p.word = None;
                }
                p.end_word();
                while matches!(chars.get(*at), Some('<' | '>' | '&' | '|')) {
                    *at += 1;
                }
                p.redirected = true;
            }
            '&' if next == Some('>') => p.end_word(),
            '|' if next == Some('|') => {
                *at += 1;
                p.end_simple(false);
            }
            '|' => {
                *at += usize::from(next == Some('&'));
                p.end_simple(true);
            }
            ';' | '&' => p.end_simple(false),
            '(' => {
                groups += 1;
                p.end_simple(false);
            }
            ')' => {
                p.end_simple(false);
                if groups > 0 {
                    groups -= 1;
                } else if substitution {
                    return Some(p.script);
                } else {
                    return None;
                }
            }
            _ => p.word().text.push(c),
        }
    }
    if double_quoted || substitution || groups > 0 {
        return None;
    }
    p.end_simple(false);
    Some(p.script)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(command: &str) -> bool {
        let processes = [
            "/usr/local/bin/pipishrimp run Fix app.py --accept python3 app.py & sleep 1 (",
            "-bash",
            "sshd: dev@pts/0",
        ]
        .map(String::from);
        refusal(command, &processes).is_some()
    }

    #[test]
    fn pkill_that_matches_us_or_an_ancestor_is_refused() {
        for command in [
            r#"(python3 app.py &) ; sleep 1; curl x; pkill -f "python3 app.py""#,
            "pkill -f app.py",
            "/usr/bin/pkill -9f 'python3 app'",
            "pkill -9 -f app.py",
            "pkill -KILL -f app.py",
            "pkill --signal TERM --full app.py",
            "pkill -u dev -f app.py 2>/dev/null || true",
            "pkill -f app.py>log 2>&1",
            "sudo pkill -f app.py",
            "sudo -u dev timeout 5 pkill -f app.py",
            "true && pkill -f app.py",
            "echo x | pkill -f app.py",
            "(cd /tmp; pkill -f app.py)",
            "if true; then pkill -f app.py; fi",
            "bash -c 'sleep 1; pkill -f app.py'",
            "echo \"$(pkill -f app.py)\"",
            "pkill -f 'app\\.py.*sleep'",
            "pkill -if APP.PY",
            "pkill -f sshd",
            // Not a regular expression, so it is compared as plain text.
            "pkill -f 'sleep 1 ('",
            "pkill pipishrimp",
            "pkill -9 pipi",
            "pkill -x pipishrimp",
            "pgrep -f app.py | xargs kill",
            "pgrep -f app.py | head -1 | xargs -r kill -9",
            "(pgrep -f app.py) | xargs kill",
            "kill $(pgrep -f app.py)",
            "kill -9 `pgrep -f app.py`",
            "kill \"$(pgrep -f app.py | head -1)\"",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn other_commands_run() {
        for command in [
            "pkill -f 'node server.js'",
            "pkill python3",
            "pkill app.py",
            "pkill -xf app.py",
            "pkill -f \"$NAME\"",
            "pkill -f \"app.py $PORT\"",
            "pkill -f \"$(cat name)\"",
            "pkill -P $$ -f app.py",
            "pgrep -f app.py",
            "pgrep -af app.py | grep -v pipishrimp | xargs kill",
            "pids=$(pgrep -f app.py); echo $pids",
            "echo pkill -f app.py",
            "echo 'x; pkill -f app.py'",
            "ls # pkill -f app.py",
            "cat > stop.sh <<'EOF'\npkill -f app.py\nEOF\nchmod +x stop.sh",
            "pkill -f 'app.py",
            "kill $pid",
        ] {
            assert!(!refused(command), "{command}");
        }
        assert!(refusal("pkill -f app.py", &[]).is_none());
    }

    #[test]
    fn an_anchor_is_not_a_variable_and_exact_means_the_whole_line() {
        let processes = ["pipishrimp run ab".to_string()];
        assert!(refusal("pkill -f \"b$\"", &processes).is_some());
        assert!(refusal("pkill -xf 'pipishrimp run a.'", &processes).is_some());
        assert!(refusal("pkill -xf 'run ab'", &processes).is_none());
    }
}
