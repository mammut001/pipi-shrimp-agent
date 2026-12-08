//! `cat log.txt | pipishrimp run "why does this fail?"`: piped input becomes context for the
//! prompt. Read only when stdin is a pipe or a file (never a terminal, `/dev/null` or a socket),
//! at most [`CAP_BYTES`], and a pipe that stays silent for [`FIRST_DATA_TIMEOUT`] is skipped: a
//! parent process that leaves stdin open without writing must not hang the run.

use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

pub const CAP_BYTES: usize = 1024 * 1024;
pub const FIRST_DATA_TIMEOUT: Duration = Duration::from_secs(3);
/// `PIPISHRIMP_STDIN_WAIT=<seconds>`: wait longer for a slow producer
/// (`cargo test 2>&1 | pipishrimp run "why does it fail?"`).
pub const WAIT_ENV: &str = "PIPISHRIMP_STDIN_WAIT";

/// How long to wait for the first piped byte.
pub fn first_data_timeout() -> Duration {
    std::env::var(WAIT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(FIRST_DATA_TIMEOUT)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Piped {
    /// The input, and whether it was cut at the cap.
    Data(String, bool),
    /// Nothing to read (closed at once, or not a pipe/file).
    Nothing,
    /// A pipe that stayed open without data.
    Silent,
}

/// Whether fd 0 is something to read context from.
pub fn stdin_is_piped() -> bool {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata("/dev/stdin")
            .map(|m| m.file_type().is_fifo() || m.file_type().is_file())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Read `reader` on a helper thread: give up if no byte arrives within `first`, otherwise read
/// to the end (or `cap` bytes).
pub fn read_piped<R: Read + Send + 'static>(mut reader: R, first: Duration, cap: usize) -> Piped {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut data = match rx.recv_timeout(first) {
        Ok(chunk) => chunk,
        Err(mpsc::RecvTimeoutError::Timeout) => return Piped::Silent,
        Err(mpsc::RecvTimeoutError::Disconnected) => return Piped::Nothing,
    };
    let mut truncated = false;
    while data.len() < cap {
        match rx.recv() {
            Ok(chunk) => data.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    if data.len() > cap {
        data.truncate(cap);
        truncated = true;
    } else if data.len() == cap {
        // Exactly at the cap with more possibly coming: say it may be cut.
        truncated = rx.recv_timeout(Duration::from_millis(50)).is_ok();
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    if text.trim().is_empty() {
        Piped::Nothing
    } else {
        Piped::Data(text, truncated)
    }
}

/// The prompt with the piped input attached.
pub fn with_context(prompt: &str, input: &str, truncated: bool) -> String {
    let note = if truncated {
        format!(" (cut at {} KB)", CAP_BYTES / 1024)
    } else {
        String::new()
    };
    format!(
        "{prompt}\n\n<stdin{note}>\n{}\n</stdin>",
        input.trim_end_matches('\n')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_is_read_to_the_end() {
        let r = read_piped(&b"line 1\nline 2\n"[..], Duration::from_secs(1), CAP_BYTES);
        assert_eq!(r, Piped::Data("line 1\nline 2\n".into(), false));
        assert_eq!(
            with_context("explain", "line 1\nline 2\n", false),
            "explain\n\n<stdin>\nline 1\nline 2\n</stdin>"
        );
    }

    #[test]
    fn empty_or_blank_input_is_nothing() {
        assert_eq!(
            read_piped(&b""[..], Duration::from_secs(1), CAP_BYTES),
            Piped::Nothing
        );
        assert_eq!(
            read_piped(&b"  \n"[..], Duration::from_secs(1), CAP_BYTES),
            Piped::Nothing
        );
    }

    #[test]
    fn input_over_the_cap_is_cut() {
        let big = vec![b'x'; 5000];
        match read_piped(std::io::Cursor::new(big), Duration::from_secs(1), 1000) {
            Piped::Data(t, true) => assert_eq!(t.len(), 1000),
            other => panic!("{other:?}"),
        }
        assert!(with_context("p", "x", true).contains("<stdin (cut at 1024 KB)>"));
    }

    #[test]
    fn a_silent_open_pipe_does_not_hang() {
        struct Never;
        impl Read for Never {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_secs(3600));
                Ok(0)
            }
        }
        let t = std::time::Instant::now();
        assert_eq!(
            read_piped(Never, Duration::from_millis(100), CAP_BYTES),
            Piped::Silent
        );
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
