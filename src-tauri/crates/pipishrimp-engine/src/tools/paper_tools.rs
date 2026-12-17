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
/// Most characters of a PDF's text returned (the text is returned twice in the result).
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
    Ok(json!({
        "filePath": resolved_path.to_string_lossy(),
        "text": text,
        "sections": [{ "heading": "Document", "text": text }],
    })
    .to_string())
}

async fn execute_arxiv_search_tool(args: &Value) -> AppResult<String> {
    let query = require_string_arg(args, &["query"], "arxiv_search requires query")?;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 20);
    let url = format!(
        "https://export.arxiv.org/api/query?search_query=all:{}&start=0&max_results={}",
        urlencoding::encode(&query),
        limit
    );
    let feed = fetch_arxiv_feed(&url, ARXIV_TIMEOUT).await?;
    let papers = parse_arxiv_atom_feed(&feed)?;
    Ok(json!({ "papers": papers }).to_string())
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
}
