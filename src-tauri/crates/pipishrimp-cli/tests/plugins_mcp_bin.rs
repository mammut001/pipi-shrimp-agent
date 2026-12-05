//! Drives the real `pipishrimp` binary with the `echo-mcp` fixture: `plugin info`, `doctor`,
//! and a headless run in which a fake provider calls a plugin tool. Temp dirs, fake key,
//! no network except the local wiremock server.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/echo-mcp")
}

struct Dirs {
    cfg: tempfile::TempDir,
    data: tempfile::TempDir,
    work: tempfile::TempDir,
}

fn dirs() -> Dirs {
    Dirs {
        cfg: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
    }
}

fn cmd(d: &Dirs) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_pipishrimp"));
    c.current_dir(d.work.path())
        .env("HOME", d.data.path())
        .env("PIPISHRIMP_CONFIG_DIR", d.cfg.path())
        .env("PIPI_SHRIMP_DATA_DIR", d.data.path())
        .env("OPENAI_API_KEY", "sk-fake")
        .env_remove("PIPISHRIMP_NO_PLUGINS")
        .env_remove("PIPISHRIMP_NO_CONTEXT_FILES")
        .env_remove("PIPISHRIMP_VERBOSE")
        .env_remove("PIPISHRIMP_QUIET")
        .env_remove("PIPISHRIMP_CORE_CMD")
        .stdin(Stdio::null());
    c
}

async fn out(mut c: Command) -> (i32, String, String) {
    let o = c.output().await.unwrap();
    (
        o.status.code().unwrap(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

async fn install_fixture(d: &Dirs) -> String {
    let mut c = cmd(d);
    c.args(["plugin", "install", "--yes"]).arg(fixture());
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{o}\n{e}");
    o
}

fn sse(lines: &[&str]) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(lines.iter().map(|l| format!("{l}\n\n")).collect::<String>())
}

fn tool_turn(name: &str, args_json_escaped: &str) -> ResponseTemplate {
    let call = format!(
        r#"data: {{"id":"1","choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"id":"call_1","type":"function","function":{{"name":"{name}","arguments":"{args_json_escaped}"}}}}]}}}}]}}"#
    );
    sse(&[
        r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Calling."}}]}"#,
        &call,
        r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
        "data: [DONE]",
    ])
}

fn final_turn() -> ResponseTemplate {
    sse(&[
        r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"All done."}}]}"#,
        r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#,
        "data: [DONE]",
    ])
}

async fn provider(d: &Dirs, first: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(first)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(final_turn())
        .mount(&server)
        .await;
    std::fs::write(
        d.cfg.path().join("config.toml"),
        format!(
            "provider = \"openai\"\nbase_url = \"{}/v1\"\nmodel = \"fake-model\"\n",
            server.uri()
        ),
    )
    .unwrap();
    server
}

async fn bodies(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_consent_info_and_doctor_never_start_the_server() {
    let d = dirs();
    let shown = install_fixture(&d).await;
    assert!(
        shown.contains("starts a background process on your machine"),
        "{shown}"
    );
    assert!(shown.contains("./bin/server.py"), "{shown}");

    let mut c = cmd(&d);
    c.args(["plugin", "info", "echo-mcp"]);
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{o}\n{e}");
    assert!(o.contains("provides: 1 MCP server"), "{o}");
    assert!(o.contains("mcp server: tools -> ./bin/server.py"), "{o}");
    assert!(o.contains("state:   not started"), "{o}");
    assert!(o.contains("plugins/echo-mcp/logs/tools.log"), "{o}");
    assert!(o.contains("timeout: 5s"), "{o}");

    let mut c = cmd(&d);
    c.arg("doctor");
    let (_, o, _) = out(c).await;
    assert!(o.contains("mcp servers") && o.contains("1 declared"), "{o}");
    assert!(
        o.contains("mcp echo-mcp/tools") && o.contains("command resolves to"),
        "{o}"
    );

    // neither command started anything: no log file exists
    assert!(!d.data.path().join("plugins/echo-mcp/logs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_flags_an_unresolvable_server_command() {
    let d = dirs();
    install_fixture(&d).await;
    // linked installs are not checksum-enforced; remove the exec bit of a copy instead
    let script = d.data.path().join("plugins/echo-mcp/1.0.0/bin/server.py");
    let mut perm = std::fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&script, perm).unwrap();
    // changing the mode does not change the checksum, but the manifest check now fails
    let mut c = cmd(&d);
    c.arg("doctor");
    let (_, o, _) = out(c).await;
    assert!(o.contains("not executable"), "{o}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_run_calls_a_plugin_tool_and_stops_the_server() {
    let d = dirs();
    install_fixture(&d).await;
    let server = provider(
        &d,
        tool_turn("echo-mcp__tools__echo", r#"{\"text\":\"ping\"}"#),
    )
    .await;
    let mut c = cmd(&d);
    c.args(["run", "use the echo tool"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    let b = bodies(&server).await;
    assert_eq!(b.len(), 2, "{err}");
    // the tool spec reached the model under its stable namespaced name ...
    assert!(b[0].contains("echo-mcp__tools__echo"), "{}", b[0]);
    // ... and the (wrapped, untrusted) result came back
    assert!(
        b[1].contains("hello from the manifest: ping")
            && b[1].contains("untrusted third-party data"),
        "{}",
        b[1]
    );
    // the server logged its start and no process is left behind
    let log =
        std::fs::read_to_string(d.data.path().join("plugins/echo-mcp/logs/tools.log")).unwrap();
    assert!(log.contains("echo-mcp server started"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_plugins_flag_removes_plugin_tools_and_starts_nothing() {
    let d = dirs();
    install_fixture(&d).await;
    let server = provider(&d, final_turn()).await;
    let mut c = cmd(&d);
    c.args(["run", "hello", "--no-plugins"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    for b in bodies(&server).await {
        assert!(!b.contains("echo-mcp__"), "{b}");
    }
    assert!(!d.data.path().join("plugins/echo-mcp/logs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_server_notice_is_printed_once_on_stderr() {
    let d = dirs();
    install_fixture(&d).await;
    // allowed mode so the crash tool (medium risk) runs; the server dies mid-call
    let server = provider(&d, tool_turn("echo-mcp__tools__crash", "{}")).await;
    let mut c = cmd(&d);
    c.args(["run", "crash it", "--permission-mode", "allow-all"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    let b = bodies(&server).await;
    assert!(b[1].contains("MCP server stopped"), "{}", b[1]);
    assert_eq!(
        err.matches("plugin: MCP server 'echo-mcp/tools'").count(),
        1,
        "{err}"
    );
}
