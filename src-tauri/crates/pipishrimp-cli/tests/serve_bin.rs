//! The real `pipishrimp serve` process.
#![cfg(unix)]

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// A signal must end `serve` through its handler (which takes running commands along), not
/// through the default action, which would leave them behind.
#[tokio::test]
async fn sigterm_is_handled() {
    let cfg = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pipishrimp"))
        .arg("serve")
        .current_dir(data.path())
        .env("HOME", data.path())
        .env("PIPISHRIMP_CONFIG_DIR", cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", data.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // An answer means the server is up, so the handler is installed.
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"config.get\",\"params\":{\"key\":\"orchestrator\"}}\n",
        )
        .await
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(30), lines.next_line())
        .await
        .expect("no answer")
        .unwrap()
        .expect("serve closed its output");
    let pid = child.id().unwrap() as i32;
    // SAFETY: signals the child this test spawned and has not reaped yet.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("serve did not exit")
        .unwrap();
    assert_eq!(status.code(), Some(143), "{status:?}");
}
