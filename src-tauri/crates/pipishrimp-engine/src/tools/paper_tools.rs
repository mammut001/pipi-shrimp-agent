//! Paper-reading tools for the agent: `pdf_read` (poppler's `pdftotext`) and `arxiv_search`.

use std::path::Path;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::file_ops::resolve_path;
use crate::utils::{AppError, AppResult};

pub const PAPER_TOOL_NAMES: &[&str] = &["pdf_read", "arxiv_search"];

const ARXIV_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ARXIV_TIMEOUT: Duration = Duration::from_secs(30);
const ARXIV_TIMEOUT_MESSAGE: &str = "arXiv did not answer in time; try again or narrow the query";

/// One arXiv search hit.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PaperReference {
    source: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    authors: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    year: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    venue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_url: Option<String>,
    #[serde(rename = "abstract", skip_serializing_if = "Option::is_none")]
    abstract_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    citation_key: Option<String>,
}

/// `Ok(None)` when `tool_name` is not a paper tool.
pub async fn execute_tool(
    tool_name: &str,
    args: &Value,
    work_dir: Option<&str>,
) -> AppResult<Option<String>> {
    Ok(match tool_name {
        "pdf_read" => Some(execute_pdf_read_tool(args, work_dir).await?),
        "arxiv_search" => Some(execute_arxiv_search_tool(args).await?),
        _ => None,
    })
}

fn require_string_arg(args: &Value, keys: &[&str], message: &str) -> AppResult<String> {
    for key in keys {
        if let Some(value) = args.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err(AppError::InvalidInput(message.to_string()))
}

/// Longest a PDF text extraction may run.
const PDF_TIMEOUT: Duration = Duration::from_secs(60);
/// Most characters of a PDF's text returned.
const MAX_PDF_TEXT_CHARS: usize = 100_000;

/// `text` cut to `max` characters, with a note saying how much was left out.
fn cap_pdf_text(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n\n[pdf_read: text cut at {max} of {total} characters; call pdf_read again with firstPage and lastPage to read other pages]")
}

async fn run_command(program: &str, args: &[&str], cwd: &Path) -> AppResult<std::process::Output> {
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        // the timeout above drops this future: the process must go with it
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| {
            let hint = if error.kind() == std::io::ErrorKind::NotFound && program == "pdftotext" {
                " (install poppler: `brew install poppler` or `apt install poppler-utils`)"
            } else {
                ""
            };
            AppError::ProcessError(format!("Failed to run {program}: {error}{hint}"))
        })
}

fn output_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn extract_arxiv_tag(entry: &str, tag: &str) -> Option<String> {
    let pattern = format!(r"<{tag}[^>]*>([\s\S]*?)</{tag}>");
    let regex = Regex::new(&pattern).ok()?;
    regex
        .captures(entry)
        .and_then(|captures| captures.get(1))
        .map(|capture| {
            capture
                .as_str()
                .replace("<![CDATA[", "")
                .replace("]]>", "")
                .trim()
                .to_string()
        })
}

fn parse_arxiv_atom_feed(feed: &str) -> AppResult<Vec<PaperReference>> {
    let author_regex = Regex::new(r"<name>([^<]+)</name>")
        .map_err(|error| AppError::InternalError(format!("Invalid arXiv author regex: {error}")))?;

    // A query arXiv cannot run is answered with a feed holding one entry that says why.
    if let Some(entry) = feed
        .split("<entry>")
        .skip(1)
        .find(|entry| extract_arxiv_tag(entry, "id").is_some_and(|id| id.contains("/api/errors")))
    {
        let why = extract_arxiv_tag(entry, "summary").unwrap_or_default();
        return Err(AppError::InvalidInput(format!(
            "arXiv rejected the query: {why}"
        )));
    }

    Ok(feed
        .split("<entry>")
        .skip(1)
        .map(|entry| {
            let original_url = extract_arxiv_tag(entry, "id");
            let title = extract_arxiv_tag(entry, "title")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Untitled arXiv paper".to_string());
            let abstract_text = extract_arxiv_tag(entry, "summary");
            let year = extract_arxiv_tag(entry, "published").and_then(|published| {
                published
                    .get(0..4)
                    .and_then(|year| year.parse::<i64>().ok())
            });
            let authors: Vec<String> = author_regex
                .captures_iter(entry)
                .filter_map(|captures| {
                    captures
                        .get(1)
                        .map(|author| author.as_str().trim().to_string())
                })
                .filter(|author| !author.is_empty())
                .collect();

            PaperReference {
                source: "arxiv".to_string(),
                title,
                authors: if authors.is_empty() {
                    None
                } else {
                    Some(authors)
                },
                year,
                venue: None,
                file_path: None,
                original_url,
                abstract_text,
                citation_key: None,
            }
        })
        .collect())
}

async fn execute_pdf_read_tool(args: &Value, work_dir: Option<&str>) -> AppResult<String> {
    let path = require_string_arg(args, &["path", "filePath"], "pdf_read requires path")?;
    let resolved_path = resolve_path(&path, work_dir)?;
    let page = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(Value::as_u64))
            .filter(|n| *n >= 1)
            .map(|n| n.to_string())
    };
    let (first, last) = (
        page(&["firstPage", "first_page"]),
        page(&["lastPage", "last_page"]),
    );
    let path_arg = resolved_path.to_string_lossy().into_owned();
    let mut pdf_args: Vec<&str> = vec!["-layout", "-nopgbrk"];
    if let Some(f) = &first {
        pdf_args.extend(["-f", f.as_str()]);
    }
    if let Some(l) = &last {
        pdf_args.extend(["-l", l.as_str()]);
    }
    pdf_args.extend([path_arg.as_str(), "-"]);
    let output = tokio::time::timeout(
        PDF_TIMEOUT,
        run_command(
            "pdftotext",
            &pdf_args,
            resolved_path.parent().unwrap_or_else(|| Path::new("/")),
        ),
    )
    .await
    .map_err(|_| {
        AppError::ProcessError(format!(
            "pdftotext did not finish within {} s; the PDF may be huge or damaged",
            PDF_TIMEOUT.as_secs()
        ))
    })??;

    if !output.status.success() {
        let stderr = output_string(&output.stderr);
        return Err(AppError::ProcessError(if stderr.is_empty() {
            format!("Failed to read PDF: {}", resolved_path.display())
        } else {
            stderr
        }));
    }

    let text = cap_pdf_text(&output_string(&output.stdout), MAX_PDF_TEXT_CHARS);
    Ok(pdf_result(&resolved_path, &text))
}

/// The text goes in once: the whole result stays in the conversation and is sent with every request.
fn pdf_result(path: &Path, text: &str) -> String {
    json!({
        "filePath": path.to_string_lossy(),
        "text": text,
    })
    .to_string()
}

const ARXIV_API: &str = "https://export.arxiv.org/api/query";

async fn execute_arxiv_search_tool(args: &Value) -> AppResult<String> {
    let query = require_string_arg(args, &["query"], "arxiv_search requires query")?;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 20);
    let papers = search_arxiv(ARXIV_API, &query, limit).await?;
    Ok(json!({ "papers": papers }).to_string())
}

/// How many hits are fetched for plain words: arXiv may rank the paper of that very title low.
const ARXIV_TITLE_POOL: u64 = 20;

/// The first of [`arxiv_queries`] that finds something. For plain words, papers titled exactly
/// like the query come first.
async fn search_arxiv(api: &str, query: &str, limit: u64) -> AppResult<Vec<PaperReference>> {
    let plain = !is_fielded(query) && !is_boolean(query);
    let wanted = title_key(query);
    let max_results = if plain {
        limit.max(ARXIV_TITLE_POOL)
    } else {
        limit
    };
    for search in arxiv_queries(query) {
        let url = format!(
            "{api}?search_query={}&start=0&max_results={max_results}",
            urlencoding::encode(&search)
        );
        let feed = fetch_arxiv_feed(&url, ARXIV_TIMEOUT).await?;
        let mut papers = parse_arxiv_atom_feed(&feed)?;
        if !papers.is_empty() {
            if plain {
                // Stable: the others keep arXiv's order.
                papers.sort_by_key(|paper| title_key(&paper.title) != wanted);
                papers.truncate(limit as usize);
            }
            return Ok(papers);
        }
    }
    Ok(Vec::new())
}

/// A title without case, punctuation or extra spaces.
fn title_key(title: &str) -> String {
    title
        .replace("&amp;", "&")
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

const ARXIV_FIELDS: [&str; 9] = [
    "ti:", "au:", "abs:", "co:", "jr:", "cat:", "rn:", "id:", "all:",
];
const ARXIV_OPERATORS: [&str; 3] = ["AND", "OR", "ANDNOT"];
/// Words arXiv does not index: `AND`ing them in finds nothing.
const STOP_WORDS: [&str; 24] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "into", "is", "it", "of",
    "on", "or", "that", "the", "this", "to", "via", "we", "with",
];

fn is_fielded(query: &str) -> bool {
    query.split_whitespace().any(|word| {
        let word = word.trim_start_matches(['(', '"']);
        ARXIV_FIELDS.iter().any(|field| word.starts_with(field))
    })
}

fn is_boolean(query: &str) -> bool {
    query
        .split_whitespace()
        .any(|word| ARXIV_OPERATORS.contains(&word.trim_matches(['(', ')'])))
}

/// The `search_query` values to try, in order. A bare `all:several words` is an OR of each word,
/// so plain words are tried as a title or phrase, then all together, and only then as before.
fn arxiv_queries(query: &str) -> Vec<String> {
    if is_fielded(query) {
        return vec![query.to_string()];
    }
    if is_boolean(query) {
        return vec![arxiv_boolean_query(query)];
    }
    let as_before = format!("all:{query}");
    if query.split_whitespace().count() < 2 {
        return vec![as_before];
    }
    let phrase = query.replace(['"', '\\'], " ");
    let phrase = phrase.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut queries = vec![format!("ti:\"{phrase}\" OR all:\"{phrase}\"")];
    let words: Vec<String> = query
        .replace(['"', '(', ')'], " ")
        .split_whitespace()
        .filter(|word| !STOP_WORDS.contains(&word.to_lowercase().as_str()))
        .map(|word| format!("all:{word}"))
        .collect();
    if !words.is_empty() {
        queries.push(words.join(" AND "));
    }
    queries.push(as_before);
    queries
}

/// `a AND (b OR "c d")` -> `all:a AND (all:b OR all:"c d")`. Words with no operator between
/// them must all match.
fn arxiv_boolean_query(query: &str) -> String {
    static TOKEN_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
        Regex::new(r#""[^"]*"|[()]|[^\s()"]+"#).expect("valid arXiv token regex")
    });
    let mut out = String::new();
    // Whether the next term needs an operator before it.
    let mut after_term = false;
    for token in TOKEN_RE.find_iter(query).map(|m| m.as_str()) {
        let operator = ARXIV_OPERATORS.contains(&token);
        if !operator && token != ")" && after_term {
            out.push_str(" AND");
        }
        if !out.is_empty() && !out.ends_with('(') && token != ")" {
            out.push(' ');
        }
        if !operator && token != "(" && token != ")" {
            out.push_str("all:");
        }
        out.push_str(token);
        after_term = !operator && token != "(";
    }
    out
}

/// GET the arXiv feed; `timeout` bounds the whole request including the body read.
async fn fetch_arxiv_feed(url: &str, timeout: Duration) -> AppResult<String> {
    let client = reqwest::Client::builder()
        .connect_timeout(ARXIV_CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(|error| AppError::ProcessError(format!("Failed to build HTTP client: {error}")))?;
    let response = client.get(url).send().await.map_err(|error| {
        if error.is_timeout() {
            AppError::ProcessError(ARXIV_TIMEOUT_MESSAGE.to_string())
        } else {
            AppError::ProcessError(format!("arxiv_search failed: {error}"))
        }
    })?;
    if !response.status().is_success() {
        return Err(AppError::ProcessError(format!(
            "arxiv_search failed with HTTP {}",
            response.status()
        )));
    }
    response.text().await.map_err(|error| {
        if error.is_timeout() {
            AppError::ProcessError(ARXIV_TIMEOUT_MESSAGE.to_string())
        } else {
            AppError::ProcessError(format!("Failed to read arXiv response: {error}"))
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn pdf_text_is_cut_with_a_note() {
        assert_eq!(super::cap_pdf_text("abc", 10), "abc");
        let cut = super::cap_pdf_text(&"é".repeat(50), 10);
        assert!(cut.starts_with(&"é".repeat(10)) && cut.contains("cut at 10 of 50"));
    }

    use super::*;

    const FEED: &str = r#"<feed><entry><id>http://arxiv.org/abs/1</id><title> Label  Smoothing </title>
<summary>It helps.</summary><published>2019-06-06T00:00:00Z</published>
<author><name>A. Author</name></author><author><name>B. Author</name></author></entry>
<entry><title></title></entry></feed>"#;

    #[test]
    fn parses_an_arxiv_atom_feed() {
        let papers = parse_arxiv_atom_feed(FEED).unwrap();
        assert_eq!(papers.len(), 2);
        assert_eq!(papers[0].year, Some(2019));
        assert_eq!(papers[0].authors.as_deref().unwrap().len(), 2);
        assert_eq!(
            papers[0].original_url.as_deref(),
            Some("http://arxiv.org/abs/1")
        );
        assert_eq!(papers[1].title, "Untitled arXiv paper");
    }

    #[tokio::test]
    async fn stalled_arxiv_server_times_out_with_a_clear_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accept and hold connections without ever answering.
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });

        let error = fetch_arxiv_feed(&format!("http://127.0.0.1:{port}/"), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("did not answer"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn unknown_tools_and_missing_arguments_are_clean_errors() {
        assert!(execute_tool("nope", &json!({}), None)
            .await
            .unwrap()
            .is_none());
        assert!(execute_tool("pdf_read", &json!({}), None).await.is_err());
        assert!(execute_tool("arxiv_search", &json!({}), None)
            .await
            .is_err());
    }

    #[test]
    fn pdf_text_is_in_the_result_once() {
        let out = pdf_result(Path::new("/tmp/p.pdf"), "unmistakable text");
        assert_eq!(out.matches("unmistakable text").count(), 1, "{out}");
        assert!(!out.contains("sections"), "{out}");
    }

    #[test]
    fn plain_words_are_not_an_or_of_each_word() {
        assert_eq!(
            arxiv_queries("attention is all you need"),
            [
                r#"ti:"attention is all you need" OR all:"attention is all you need""#,
                "all:attention AND all:all AND all:you AND all:need",
                "all:attention is all you need",
            ]
        );
        assert_eq!(arxiv_queries("distillation"), ["all:distillation"]);
        for fielded in [
            "au:Hinton AND ti:distilling",
            "(cat:cs.LG OR cat:stat.ML)",
            r#"ti:"label smoothing""#,
        ] {
            assert_eq!(arxiv_queries(fielded), [fielded]);
        }
        assert_eq!(
            arxiv_queries(r#"bert AND (pruning OR "weight sharing") ANDNOT vision"#),
            [r#"all:bert AND (all:pruning OR all:"weight sharing") ANDNOT all:vision"#]
        );
    }

    #[test]
    fn an_arxiv_error_entry_is_an_error_not_a_paper() {
        let feed = r#"<feed><entry><id>https://arxiv.org/api/errors</id><title>Error</title>
<summary>Invalid query string</summary></entry></feed>"#;
        let error = parse_arxiv_atom_feed(feed).unwrap_err();
        assert!(
            error.to_string().contains("Invalid query string"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_empty_answer_moves_on_to_the_next_query() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/q", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for body in ["<feed></feed>", FEED] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let n = stream.read(&mut request).unwrap();
                seen.push(String::from_utf8_lossy(&request[..n]).into_owned());
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        let papers = search_arxiv(&api, "label smoothing", 5).await.unwrap();
        assert_eq!(papers.len(), 2);
        let seen = server.join().unwrap();
        assert!(
            seen[0].contains("search_query=ti%3A%22label"),
            "{}",
            seen[0]
        );
        assert!(
            seen[1].contains("search_query=all%3Alabel%20AND%20all%3Asmoothing&"),
            "{}",
            seen[1]
        );
    }

    #[tokio::test]
    async fn the_paper_with_that_very_title_comes_first() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/q", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let body = "<feed><entry><title>Attention Is All You Need In 2026</title></entry>\
                <entry><title>Another</title></entry>\
                <entry><title>Attention  Is All\n You Need.</title></entry></feed>";
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let n = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        let papers = search_arxiv(&api, "attention is all you need", 2)
            .await
            .unwrap();
        let titles: Vec<&str> = papers.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Attention  Is All\n You Need.",
                "Attention Is All You Need In 2026"
            ]
        );
        let seen = server.join().unwrap();
        assert!(seen.contains("max_results=20 "), "{seen}");
    }
}
