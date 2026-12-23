//! Links clicked in the transcript: the webview drops `target="_blank"`, so the shell opens them.

use std::process::{Command, Stdio};

/// Web and mail links only: never a file path, another scheme or something read as an option.
fn url_allowed(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| lower.len() > scheme.len() && lower.starts_with(scheme))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The system's opener, with the URL as one argument and no shell.
fn opener(url: &str) -> Command {
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(url);
    cmd
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !url_allowed(&url) {
        return Err("only http, https and mailto links can be opened".to_string());
    }
    let mut child = opener(&url)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not open the link: {e}"))?;
    // Reap it without making the app wait for the browser.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::url_allowed;

    #[test]
    fn only_web_and_mail_links_are_opened() {
        assert!(url_allowed("https://example.com/pull/1?a=b&c=d"));
        assert!(url_allowed("HTTP://example.com"));
        assert!(url_allowed("mailto:someone@example.com"));
        assert!(!url_allowed("file:///etc/passwd"));
        assert!(!url_allowed("javascript:alert(1)"));
        assert!(!url_allowed("/Applications/Calculator.app"));
        assert!(!url_allowed("-a Calculator"));
        assert!(!url_allowed("https://"));
        assert!(!url_allowed("https://example.com\n-a"));
        assert!(!url_allowed(""));
    }
}
