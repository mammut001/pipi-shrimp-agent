use crate::models::{ExecuteCodeResponse, ToolExecutionStatus};
use once_cell::sync::Lazy;
use regex::Regex;

/// Characters of one command output (stdout, stderr each) kept for the model. Dense output such as
/// `grep -rn` over code is about one token per two characters, so the old 12,000 could put 7k
/// tokens into the context in one go; those are written to the prompt cache once and read on every
/// later request. 6,000 passed every task of a 72-run check without a loss; the middle is cut, not
/// the end, because a failing test or an error is usually printed last.
/// `PIPISHRIMP_OUTPUT_CAP_CHARS=<n>` overrides it (at least 500).
const MAX_OUTPUT_CHARS: usize = 6_000;

fn max_output_chars() -> usize {
    std::env::var("PIPISHRIMP_OUTPUT_CAP_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 500)
        .unwrap_or(MAX_OUTPUT_CHARS)
}

static ANSI_ESCAPE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\x1B\[[0-?]*[ -/]*[@-~]").expect("valid ansi regex"));
// Header forms `name: value` and echoed JSON / quoted `"name": "value"`; bearer tokens may be
// base64 (RFC 6750 b64token: `+ / ~` and trailing `=`).
pub(crate) static AUTH_HEADER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?im)(["']?authorization["']?\s*[:=]\s*["']?)([^"'\r\n,}]+)"#)
        .expect("valid auth regex")
});
pub(crate) static BEARER_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bbearer\s+[a-z0-9._~+/-]{8,}=*").expect("valid bearer regex"));
pub(crate) static X_API_KEY_HEADER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?im)(["']?x-api-key["']?\s*[:=]\s*["']?)([^"'\r\n,}]+)"#)
        .expect("valid x-api-key regex")
});
static SECRET_ASSIGNMENT_RE: Lazy<Regex> = Lazy::new(|| {
    // AUDIT-FIX [fix-3#13] — The previous pattern matched anything
    // ending in `TOKEN=`/`SECRET=`/`PASSWORD=`/`API_KEY=`, including benign
    // log lines like `PASSWORD_POLICY=complex`. Require the *value* to look
    // like a secret (>=8 chars, not a plain English word) and the assignment
    // to look like an environment-style declaration.
    Regex::new(r"(?im)^([A-Z][A-Z0-9_]*(TOKEN|SECRET|PASSWORD|API_KEY)[A-Z0-9_]*=)([^\s\r\n]{8,})$")
        .expect("valid secret assignment regex")
});
static API_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\b(sk-[A-Za-z0-9_-]{8,}|sk-ant-[A-Za-z0-9_-]{8,}|ghp_[A-Za-z0-9]{8,})\b")
        .expect("valid api key regex")
});
static URL_CREDENTIAL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\bhttps?://[^/\s:@]+:[^/\s@]+@").expect("valid url credential regex")
});
static URL_TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
    // An opening quote belongs to the prefix, so a quoted value is still redacted; the value ends
    // at a quote or backtick, so the code after it stays.
    Regex::new(r#"([?&](?:token|key|api_key|access_token)=(["'`])?)([^&#\s"'`]+)"#)
        .expect("valid url token regex")
});
static WINDOWS_HOME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[A-Z]:\\Users\\[^\\/\s]+").expect("valid windows home regex"));
static CONTROL_CHAR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[\x00-\x08\x0B-\x1F\x7F]").expect("valid control char regex"));

pub fn sanitize_execute_code_output(
    stdout: &[u8],
    stderr: &[u8],
    exit_code: i32,
    cwd: Option<&str>,
    timed_out: bool,
    execution_id: &str,
    status: ToolExecutionStatus,
) -> ExecuteCodeResponse {
    let stdout_bytes = stdout.len();
    let stderr_bytes = stderr.len();

    let sanitized_stdout = sanitize_text(&String::from_utf8_lossy(stdout));
    let sanitized_stderr = sanitize_text(&String::from_utf8_lossy(stderr));
    let (stdout, stdout_truncated) = truncate_text(sanitized_stdout);
    let (stderr, stderr_truncated) = truncate_text(sanitized_stderr);

    ExecuteCodeResponse {
        execution_id: execution_id.to_string(),
        status,
        stdout,
        stderr,
        exit_code,
        duration_s: None,
        cwd: cwd.map(str::to_string),
        stdout_bytes,
        stderr_bytes,
        output_truncated: stdout_truncated || stderr_truncated,
        sanitized: true,
        timed_out,
    }
}

/// The value after `authorization =` / `x-api-key:` is code or a placeholder, not a credential:
/// a call, a variable reference, a comparison, a type annotation, or nothing but a scheme word.
/// Every form must be the whole value; anything else is redacted.
fn header_value_is_code(value: &str) -> bool {
    static CODE_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:",
            // a call that is the whole value: request.headers.get(  auth_header(cfg)
            r"(?:await\s+)?[a-z_][\w.:]*\((?:(?-i:[a-z_][a-z_.]*)?\);?)?",
            // a member path: req.headers.authorization
            r"|[a-z_]+(?:\.[a-z_]+)+;?",
            // an index into one: req.headers[
            r"|[a-z_]+(?:\??\.[a-z_]+)*\[",
            // a template literal that opens with a variable: `Bearer ${session.token
            r"|`(?:(?:bearer|basic|token)\s+)?\$\{[a-z_]+(?:\??\.[a-z_]+)*",
            // the rest of `==` / `===` against a keyword, a small number or a plain name
            r"|==?\s*(?:(?:null|undefined|none|nil|true|false|[0-9]{1,3}",
            r"|(?-i:[a-z]{1,24}(?:[A-Z][a-z]+){0,3}|[a-z]+(?:_[a-z]+){1,4}))",
            r"(?:\s*\))*\s*[;:{]?\s*\{?)?",
            // a type annotation, maybe with an empty default: str = Header(None)
            r"|(?-i:(?:Option<|Optional\[)?(?:&?str|[Ss]tring)[>\]]?",
            r"(?:\s*\|\s*(?:undefined|null|None))*",
            r"(?:\s*=\s*(?:None|Header\((?:(?:default=)?(?:None|\.\.\.))?\)?))?)",
            r"(?:\s*\))*(?:\s*->\s*[A-Za-z_]+)?\s*[;:{]?",
            // nothing, a scheme word, a string prefix, or a variable after either
            r"|(?:f|b|none|null|nil|undefined)?",
            r"|(?:(?:bearer|basic|token)\s*)?(?:(?-i:\$\{?[A-Z_][A-Z0-9_]*)|\{(?-i:[a-z_][a-z_.]*)|%s)?",
            r")$"
        ))
        .expect("valid header code regex")
    });
    CODE_RE.is_match(value.trim())
}

/// The value of `?key=` is a variable or a placeholder in source code, not a credential.
fn url_value_is_code(value: &str, quoted: bool) -> bool {
    static REF_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(concat!(
            r"^(?:",
            // ${expr}  $(cmd)  $name  $1
            r"\$(?:[{(]|(?:[A-Za-z_][A-Za-z0-9_]*|[0-9])[);,]*$)",
            // {}  {0}  {name}  {{name}}  {quote(k)}
            r"|\{(?:\{|[0-9]*[}:]|[A-Za-z_][A-Za-z0-9_.]*[}(\[!:])",
            // <your-key>  %s  %(key)s
            r"|<[A-Za-z]|%s|%\(",
            r")"
        ))
        .expect("valid url reference regex")
    });
    // Right after a quote, these mean the quote closed an empty value: `"?key="+k`.
    REF_RE.is_match(value) || (quoted && value.starts_with(['+', ')', ',', ';']))
}

/// `NAME=value` that matched the secret pattern but is a setting about a secret or a reference.
fn assignment_is_not_a_secret(name: &str, value: &str) -> bool {
    static SETTING_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)(TOKEN|SECRET|PASSWORD|API_KEY)S?_(TTL|EXPIRY|EXPIRES(_IN)?|EXPIRATION|TIMEOUT|LIFETIME|MAX_AGE|LENGTH|MIN_LENGTH|MAX_LENGTH|LEN|SIZE|LIMIT|COUNT|POLICY|ALGORITHM|ALGO)(_(MS|SEC|SECS|SECONDS|MINUTES|HOURS|DAYS))?=$")
            .expect("valid setting regex")
    });
    static REF_RE: Lazy<Regex> = Lazy::new(|| {
        // Only `${NAME}` and `$UPPER_SNAKE`: a password may start with `$` or look like a call.
        Regex::new(r"^(\$\{[A-Z_][A-Z0-9_]*\}|\$[A-Z][A-Z0-9]*(_[A-Z0-9]+)+)$")
            .expect("valid ref regex")
    });
    (SETTING_RE.is_match(name) && value.len() < 24) || REF_RE.is_match(value)
}

fn redact_header_values(re: &Regex, input: &str) -> String {
    re.replace_all(input, |c: &regex::Captures| {
        if header_value_is_code(&c[2]) {
            c[0].to_string()
        } else {
            format!("{}[redacted]", &c[1])
        }
    })
    .into_owned()
}

/// `x-api-key: <value>` in command output. Only a value that looks like a key is replaced (one
/// token of 16+ characters with a digit, not the name of a call or an index), so code that reads
/// or sets the header stays readable.
fn redact_x_api_key(input: &str) -> String {
    static VALUE_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#"(?i)(\bx-api-key["']?[ \t]*[:=][ \t]*["']?)([a-z0-9._~+/-]{16,}=*)"#)
            .expect("valid x-api-key value regex")
    });
    VALUE_RE
        .replace_all(input, |c: &regex::Captures| {
            let m = c.get(2).expect("value group");
            let code = matches!(input.as_bytes().get(m.end()), Some(b'(' | b'[' | b':'));
            if code
                || is_identifier_like(m.as_str())
                || !m.as_str().bytes().any(|b| b.is_ascii_digit())
            {
                c[0].to_string()
            } else {
                format!("{}[redacted]", &c[1])
            }
        })
        .into_owned()
}

/// A variable rather than a key: a dotted path of short names (`settings.oauth2.apiKey`) or a
/// single-case snake name (`anthropic_api_key_v2`, `API_KEY_2`).
fn is_identifier_like(value: &str) -> bool {
    let name = |s: &str| {
        s.len() <= 40
            && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    if value.contains('.') {
        return value.split('.').all(name);
    }
    value.contains('_')
        && name(value)
        && (!value.bytes().any(|b| b.is_ascii_uppercase())
            || !value.bytes().any(|b| b.is_ascii_lowercase()))
}

fn sanitize_text(input: &str) -> String {
    let mut sanitized = ANSI_ESCAPE_RE.replace_all(input, "").to_string();
    sanitized = CONTROL_CHAR_RE.replace_all(&sanitized, "").to_string();
    sanitized = redact_header_values(&AUTH_HEADER_RE, &sanitized);
    sanitized = redact_x_api_key(&sanitized);
    sanitized = BEARER_TOKEN_RE
        .replace_all(&sanitized, "Bearer [redacted]")
        .to_string();
    sanitized = SECRET_ASSIGNMENT_RE
        .replace_all(&sanitized, |c: &regex::Captures| {
            if assignment_is_not_a_secret(&c[1], &c[3]) {
                c[0].to_string()
            } else {
                format!("{}[redacted]", &c[1])
            }
        })
        .into_owned();
    sanitized = API_KEY_RE.replace_all(&sanitized, "[redacted]").to_string();
    sanitized = URL_CREDENTIAL_RE
        .replace_all(&sanitized, "https://[redacted]@")
        .to_string();
    sanitized = URL_TOKEN_RE
        .replace_all(&sanitized, |c: &regex::Captures| {
            if url_value_is_code(&c[3], c.get(2).is_some()) {
                c[0].to_string()
            } else {
                format!("{}[redacted]", &c[1])
            }
        })
        .into_owned();
    sanitized = WINDOWS_HOME_RE.replace_all(&sanitized, "~").to_string();

    sanitized
}

fn truncate_text(input: String) -> (String, bool) {
    truncate_to(input, max_output_chars())
}

/// Keep the first two thirds and the last third of `max` characters, cut the middle.
fn truncate_to(input: String, max: usize) -> (String, bool) {
    // AUDIT-FIX [fix-3#12] — `chars().count()` walks the entire string to
    // find the length (O(N)). We use a byte-length fast path for the ASCII
    // case and only fall back to `chars().count()` if the string contains
    // non-ASCII characters (rare in tool output).
    let ascii = input.is_ascii();
    let char_count = if ascii {
        input.len()
    } else {
        input.chars().count()
    };
    if char_count <= max {
        return (input, false);
    }
    let tail_len = max / 3;
    let head_len = max - tail_len;
    let (head, tail) = if ascii {
        // Safe byte slices: no codepoint boundary can be split inside ASCII.
        (
            input[..head_len].to_string(),
            input[char_count - tail_len..].to_string(),
        )
    } else {
        (
            input.chars().take(head_len).collect::<String>(),
            input
                .chars()
                .skip(char_count - tail_len)
                .collect::<String>(),
        )
    };
    (
        format!(
            "{head}\n...[{} chars cut from the middle; narrow the command (grep, head, tail, a script) to see them]...\n{tail}",
            char_count - max
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens() {
        let result = sanitize_execute_code_output(
            b"Authorization: Bearer sk-test-secret\nPATH=$HOME/project\nOPENAI_API_KEY=sk-abc12345",
            b"",
            0,
            Some("/tmp/project"),
            false,
            "exec-1",
            ToolExecutionStatus::Succeeded,
        );

        assert!(result.stdout.contains("Authorization: [redacted]"));
        assert!(result.stdout.contains("OPENAI_API_KEY=[redacted]"));
        assert!(!result.stdout.contains("sk-test-secret"));
    }

    #[test]
    fn ordinary_auth_code_passes_through() {
        for code in [
            r#"    authorization = request.headers.get("Authorization") or """#,
            r#"HEADERS = {"authorization": auth_header(cfg), "version": 2}"#,
            r#"  authorization: req.headers.authorization,"#,
            r#"headers = {"Authorization": f"Bearer {token}"}"#,
            r#"  "Authorization": "Bearer " + t,"#,
            "curl -H Authorization:$AUTH_VALUE",
            "API_TOKEN_TTL=3600_seconds",
            "PASSWORD_MIN_LENGTH=12345678",
            "API_TOKEN=${OTHER_TOKEN}",
        ] {
            assert_eq!(sanitize_text(code), code);
        }
    }

    #[test]
    fn templates_comparisons_types_and_indexing_pass_through() {
        for code in [
            "headers: { Authorization: `Bearer ${token}` }",
            "headers: { authorization: `${auth.token}` }",
            "  authorization: string;",
            "  authorization: string | undefined;",
            "    authorization: String,",
            "    authorization: Option<String>,",
            "def me(authorization: str = Header(None)):",
            "def me(authorization: str = Header(None)) -> dict:",
            "    authorization: Optional[str] = None,",
            "fn check(authorization: &str) {",
            "if (authorization == null) {",
            "if (authorization === undefined) {",
            "    if authorization == None:",
            "if authorization == expected_token {",
            "const authorization = req.headers['authorization'];",
            r#"authorization = request.headers["Authorization"]"#,
        ] {
            assert_eq!(sanitize_text(code), code);
        }
    }

    #[test]
    fn a_literal_token_in_those_forms_is_still_redacted() {
        const SECRET: &str = "c3ZjOmh1bnRlcjJodW50ZXIy";
        for input in [
            "Authorization: `Bearer S`",
            "Authorization: `S`",
            "Authorization: `Bearer S${suffix}`",
            "Authorization: `Bearer ${a || S}`",
            "authorization == S",
            "authorization=== S)",
            "authorization == null S",
            "authorization: string S",
            "authorization: str = S",
            "authorization: str = Header(S)",
            "authorization: Option<S>",
            "authorization = S[",
            "authorization = req.headers[S",
        ] {
            let input = input.replace('S', SECRET);
            let out = sanitize_text(&input);
            assert!(!out.contains(SECRET), "{input} -> {out}");
            assert!(out.contains("[redacted]"), "{input} -> {out}");
        }
    }

    #[test]
    fn real_credentials_are_still_redacted() {
        for (input, secret) in [
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            ("authorization=abc123def456ghi789", "abc123def456ghi789"),
            (
                r#"{"Authorization": "Token 9944b09199c62bcf9418"}"#,
                "9944b09199c62bcf9418",
            ),
            (
                r#""authorization": "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE""#,
                "AKIAEXAMPLE",
            ),
            (
                "Authorization: Bearer abcdefgh12345678 (expires soon)",
                "abcdefgh12345678",
            ),
            (
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENG",
                "wJalrXUtnFEMIK7MDENG",
            ),
            ("DB_PASSWORD=correcthorsebattery", "correcthorsebattery"),
            ("API_TOKEN_V2=abcd1234efgh5678", "abcd1234efgh5678"),
            (
                "API_TOKEN_TTL=abcdefghijklmnopqrstuvwxyz0123",
                "abcdefghijklmnopqrstuvwxyz0123",
            ),
        ] {
            let out = sanitize_text(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[redacted]"), "{input} -> {out}");
        }
    }

    #[test]
    fn a_password_that_looks_like_a_reference_is_redacted() {
        for (input, secret) in [
            ("DB_PASSWORD=$uperSecret123", "uperSecret123"),
            ("SMTP_PASSWORD=Winter2026(prod)", "Winter2026"),
            ("ADMIN_PASSWORD=$Tr0ub4dor", "Tr0ub4dor"),
            ("ADMIN_PASSWORD=$TR0UB4DOR", "TR0UB4DOR"),
            ("ADMIN_PASSWORD=hunter(two)", "hunter"),
            ("authorization=$uperSecret123", "uperSecret123"),
            ("Authorization: Basic $Tr0ub4dor", "Tr0ub4dor"),
        ] {
            let out = sanitize_text(input);
            assert!(!out.contains(secret), "{input} -> {out}");
            assert!(out.contains("[redacted]"), "{input} -> {out}");
        }
    }

    #[test]
    fn a_call_looking_value_does_not_exempt_the_rest_of_the_line() {
        for input in [
            "DEBUG authorization=check_scope(user=svc) upstream request sent with Authorization: Basic c3ZjOmh1bnRlcjJodW50ZXIy",
            "DEBUG authorization=check_scope(user) sent c3ZjOmh1bnRlcjJodW50ZXIy",
            "authorization=wrap(c3ZjOmh1bnRlcjJodW50ZXIy)",
        ] {
            let out = sanitize_text(input);
            assert!(!out.contains("c3ZjOmh1bnRlcjJodW50ZXIy"), "{input} -> {out}");
        }
    }

    #[test]
    fn x_api_key_header_values_are_redacted() {
        for (input, expected) in [
            ("x-api-key: abc123def456ghi789", "x-api-key: [redacted]"),
            ("> X-Api-Key:9f8e7d6c5b4a39281706", "> X-Api-Key:[redacted]"),
            (
                r#"{"x-api-key": "Zm9vYmFyMTIzNDU2Nzg5MA==", "n": 1}"#,
                r#"{"x-api-key": "[redacted]", "n": 1}"#,
            ),
            (
                "curl -H 'x-api-key: live_51H8xQ2eZvKYlo2C' https://api.example.com",
                "curl -H 'x-api-key: [redacted]' https://api.example.com",
            ),
            (
                "x-api-key: $API_KEY -H x-api-key: abc123def456ghi789",
                "x-api-key: $API_KEY -H x-api-key: [redacted]",
            ),
        ] {
            assert_eq!(sanitize_text(input), expected);
        }
    }

    #[test]
    fn ordinary_x_api_key_code_passes_through() {
        for code in [
            r#"headers["x-api-key"] = load_key(cfg)"#,
            "x-api-key: $API_KEY",
            r#"-H "x-api-key: ${ANTHROPIC_API_KEY}""#,
            r#"{"x-api-key": api_key, "v": 2}"#,
            r#"  "x-api-key": process.env.ANTHROPIC_API_KEY,"#,
            "x-api-key = load_key_from_vault_v2(cfg)",
            r#"  "x-api-key": process.env.ANTHROPIC_API_KEY_2,"#,
            "x-api-key: settings.oauth2.apiKey",
            r#"headers = {"x-api-key": anthropic_api_key_v2}"#,
            "x-api-key: <your-key>",
        ] {
            assert_eq!(sanitize_text(code), code);
        }
    }

    #[test]
    fn unix_paths_are_left_as_printed() {
        let home = dirs::home_dir().expect("home dir");
        let home = home.display();
        for text in [
            format!("{home}/project/a.rs"),
            format!("cc -I{home}/include"),
            format!("packages{home}/a.ts /mnt/backup{home}/x https://h.io{home}/x"),
        ] {
            assert_eq!(sanitize_text(&text), text);
        }
    }

    #[test]
    fn code_that_builds_a_url_passes_through() {
        for code in [
            "fetch(`/api/x?key=${encodeURIComponent(k)}`).then(r => r)",
            r#"url = base + "?key=" + k"#,
            r#"url=base+"?key="+k;"#,
            "const u = '/a?x=1&token=' + token;",
            r#"curl "$URL?token=$API_TOKEN""#,
            r#"curl "$URL?key=$(cat key.txt)""#,
            r#"f"{base}?api_key={api_key}""#,
            r#"format!("{base}?access_token={}", t)"#,
            r#""/a?key=%s" % k"#,
            r#""/a?key=%(key)s" % d"#,
            "GET /a?key=<your-key>",
        ] {
            assert_eq!(sanitize_text(code), code);
        }
    }

    #[test]
    fn url_tokens_are_still_redacted() {
        for (input, expected) in [
            ("/a?key=abc123&n=1", "/a?key=[redacted]&n=1"),
            (r#""/a?token=abc123""#, r#""/a?token=[redacted]""#),
            ("?token='abc123'", "?token='[redacted]'"),
            ("`/a?key=abc123`)", "`/a?key=[redacted]`)"),
            ("?access_token=ab(cd)ef#x", "?access_token=[redacted]#x"),
            ("?key=$2b$10$abcdef", "?key=[redacted]"),
            ("?key={3F2504E0-4F89}", "?key=[redacted]"),
        ] {
            assert_eq!(sanitize_text(input), expected);
        }
    }

    #[test]
    fn redacts_urls_and_windows_home_paths() {
        let result = sanitize_execute_code_output(
            b"https://user:pass@example.com/path?token=secret\nC:\\Users\\Alice\\project\x07",
            b"",
            0,
            Some("/tmp/project"),
            false,
            "exec-1",
            ToolExecutionStatus::Succeeded,
        );

        assert!(result
            .stdout
            .contains("https://[redacted]@example.com/path?token=[redacted]"));
        assert!(result.stdout.contains("~\\project"));
        assert!(!result.stdout.contains('\u{7}'));
    }

    #[test]
    fn long_output_keeps_the_start_and_the_end_and_says_what_was_cut() {
        let text: String = (0..20_000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let (out, cut) = truncate_to(text.clone(), 6_000);
        assert!(cut);
        assert!(out.starts_with(&text[..100]), "the start is kept");
        assert!(out.ends_with(&text[text.len() - 100..]), "the end is kept");
        assert!(
            out.contains("14000 chars cut from the middle"),
            "{}",
            &out[3900..4200]
        );
        assert!(out.len() < 6_400, "{}", out.len());
    }

    #[test]
    fn output_within_the_cap_is_untouched_and_non_ascii_is_cut_on_characters() {
        let short = "x".repeat(6_000);
        assert_eq!(truncate_to(short.clone(), 6_000), (short, false));
        let wide: String = "é世".repeat(5_000); // 10,000 characters, 25,000 bytes
        let (out, cut) = truncate_to(wide, 6_000);
        assert!(cut);
        assert!(out.starts_with("é世"), "the start is kept");
        assert!(out.ends_with('世'), "the end is kept");
        assert!(out.contains("4000 chars cut from the middle"));
    }
}
