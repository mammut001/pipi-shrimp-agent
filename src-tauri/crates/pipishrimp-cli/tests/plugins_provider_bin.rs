//! Drives the real `pipishrimp` binary with the `echo-provider` fixture (a tool-provider plugin): `plugin
//! info`, `doctor`, and headless runs in which a fake model calls provider tools. Temp dirs, fake key,
//! no network except the local wiremock server.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/echo-provider")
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

fn provider_log(d: &Dirs) -> String {
    std::fs::read_to_string(d.data.path().join("plugins/echo-provider/logs/main.log"))
        .unwrap_or_default()
}

fn provider_pids(d: &Dirs) -> Vec<i32> {
    provider_log(d)
        .lines()
        .filter_map(|l| l.split("echo-provider started pid=").nth(1))
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

fn alive(pid: i32) -> bool {
    match std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
    {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout);
            let s = s.trim();
            !s.is_empty() && !s.starts_with('Z')
        }
        Err(_) => false,
    }
}

async fn assert_all_dead(pids: &[i32]) {
    for _ in 0..60 {
        if pids.iter().all(|p| !alive(*p)) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("provider processes left behind: {pids:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_consent_info_list_and_doctor_never_start_the_provider() {
    let d = dirs();
    let shown = install_fixture(&d).await;
    assert!(
        shown.contains("starts a background process on your machine"),
        "{shown}"
    );
    assert!(shown.contains("tool providers"), "{shown}");
    assert!(shown.contains("./bin/provider.py"), "{shown}");
    assert!(
        shown.contains("can start model sessions on your behalf (their tool calls still go through the permission gate; max permission mode: ask)"),
        "{shown}"
    );

    let mut c = cmd(&d);
    c.args(["plugin", "info", "echo-provider"]);
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{o}\n{e}");
    assert!(o.contains("provides: 1 tool provider"), "{o}");
    assert!(
        o.contains("tool provider: main -> ./bin/provider.py"),
        "{o}"
    );
    assert!(o.contains("state:   not started"), "{o}");
    assert!(o.contains("plugins/echo-provider/logs/main.log"), "{o}");
    assert!(o.contains("max permission mode: ask"), "{o}");
    assert!(o.contains("timeout: 10s per call"), "{o}");
    assert!(o.contains("namespace echo-provider__<tool>"), "{o}");

    let mut c = cmd(&d);
    c.args(["plugin", "list"]);
    let (code, o, _) = out(c).await;
    assert_eq!(code, 0);
    assert!(o.contains("1 tool provider"), "{o}");

    let mut c = cmd(&d);
    c.arg("doctor");
    let (_, o, _) = out(c).await;
    assert!(
        o.contains("tool providers") && o.contains("1 declared"),
        "{o}"
    );
    assert!(
        o.contains("provider echo-provider/main") && o.contains("command resolves to"),
        "{o}"
    );

    // none of that started anything: no log file exists
    assert!(!d.data.path().join("plugins/echo-provider/logs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_flags_a_provider_command_that_cannot_run() {
    let d = dirs();
    install_fixture(&d).await;
    let script = d
        .data
        .path()
        .join("plugins/echo-provider/1.0.0/bin/provider.py");
    let mut perm = std::fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&script, perm).unwrap();
    let mut c = cmd(&d);
    c.arg("doctor");
    let (_, o, _) = out(c).await;
    assert!(o.contains("not executable"), "{o}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_run_calls_a_provider_tool_and_leaves_no_process() {
    let d = dirs();
    install_fixture(&d).await;
    let server = provider(
        &d,
        tool_turn("echo-provider__echo", r#"{\"text\":\"ping\"}"#),
    )
    .await;
    let mut c = cmd(&d);
    c.args(["run", "use the echo tool"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    let b = bodies(&server).await;
    assert_eq!(b.len(), 2, "{err}\n{}", provider_log(&d));
    // the tool reached the model under its namespaced name ...
    assert!(b[0].contains("echo-provider__echo"), "{}", b[0]);
    // ... and the provider's answer came back as the tool result
    assert!(b[1].contains("hello from the manifest: ping"), "{}", b[1]);
    let log = provider_log(&d);
    assert!(
        log.contains("echo-provider started") && log.contains("initialized"),
        "{log}"
    );
    // the provider process is gone when the CLI exits
    let pids = provider_pids(&d);
    assert_eq!(pids.len(), 1, "{log}");
    assert_all_dead(&pids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_run_lets_the_provider_drive_a_session() {
    let d = dirs();
    install_fixture(&d).await;
    // request 1: the tool call; request 2: the provider's own session turn; request 3: the
    // primary turn after the tool result (every later request answers "All done.")
    let server = provider(
        &d,
        tool_turn(
            "echo-provider__ask_model",
            r#"{\"text\":\"hello from the plugin\"}"#,
        ),
    )
    .await;
    let mut c = cmd(&d);
    c.args(["run", "ask the plugin", "--permission-mode", "allow-all"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}\n{}", provider_log(&d));
    let b = bodies(&server).await;
    assert_eq!(b.len(), 3, "{err}\n{}", provider_log(&d));
    assert!(b[1].contains("hello from the plugin"), "{}", b[1]);
    // the child's session produced "All done." and the tool result carried it back
    assert!(
        b[2].contains("All done.") && b[2].contains("turn_complete"),
        "{}",
        b[2]
    );
    assert_all_dead(&provider_pids(&d)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undeclared_provider_tools_are_refused_in_read_only_mode() {
    let d = dirs();
    install_fixture(&d).await;
    let server = provider(
        &d,
        tool_turn("echo-provider__ask_model", r#"{\"text\":\"x\"}"#),
    )
    .await;
    let mut c = cmd(&d);
    c.args([
        "run",
        "ask the plugin",
        "--permission-mode",
        "allow-read-only",
    ]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    let b = bodies(&server).await;
    assert_eq!(b.len(), 2, "{err}");
    assert!(b[1].contains("denied"), "{}", b[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_plugins_flag_removes_provider_tools_and_starts_nothing() {
    let d = dirs();
    install_fixture(&d).await;
    let server = provider(&d, final_turn()).await;
    let mut c = cmd(&d);
    c.args(["run", "hello", "--no-plugins"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    for b in bodies(&server).await {
        assert!(!b.contains("echo-provider__"), "{b}");
    }
    assert!(!d.data.path().join("plugins/echo-provider/logs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tampered_provider_package_contributes_nothing() {
    let d = dirs();
    install_fixture(&d).await;
    let script = d
        .data
        .path()
        .join("plugins/echo-provider/1.0.0/bin/provider.py");
    let mut s = std::fs::read_to_string(&script).unwrap();
    s.push_str("\n# tampered\n");
    std::fs::write(&script, s).unwrap();
    let server = provider(&d, final_turn()).await;
    let mut c = cmd(&d);
    c.args(["run", "hello"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    for b in bodies(&server).await {
        assert!(!b.contains("echo-provider__"), "{b}");
    }
    assert!(!d.data.path().join("plugins/echo-provider/logs").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_cannot_start_gives_one_notice_on_stderr() {
    let d = dirs();
    // a copy of the fixture whose command is a bare name that does not exist
    let pkg = d.work.path().join("pkg");
    std::fs::create_dir_all(pkg.join("bin")).unwrap();
    let m = std::fs::read_to_string(fixture().join("plugin.toml"))
        .unwrap()
        .replace(
            "command = \"./bin/provider.py\"",
            "command = \"pipishrimp-no-such-binary\"",
        );
    std::fs::write(pkg.join("plugin.toml"), m).unwrap();
    let mut c = cmd(&d);
    c.args(["plugin", "install", "--yes"]).arg(&pkg);
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{o}\n{e}");
    let _server = provider(&d, final_turn()).await;
    let mut c = cmd(&d);
    c.args(["run", "hello"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        err.matches("plugin: tool provider 'echo-provider/main' cannot start")
            .count(),
        1,
        "{err}"
    );
}

/// A signal mid-run must take the plugin's provider process down with the CLI: the provider is a
/// child of the CLI, and exiting on the signal skips the normal shutdown that stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn termination_signal_leaves_no_provider_process() {
    let d = dirs();
    install_fixture(&d).await;
    // the model takes a minute to answer: the run is stuck mid-turn with the provider running
    let _server = provider(
        &d,
        final_turn().set_delay(std::time::Duration::from_secs(60)),
    )
    .await;
    let mut c = cmd(&d);
    c.args(["run", "use the echo tool", "-q"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().unwrap();
    let mut pids = vec![];
    for _ in 0..200 {
        pids = provider_pids(&d);
        if !pids.is_empty() && pids.iter().all(|p| alive(*p)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!pids.is_empty(), "the provider never started");
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("the CLI ignored the signal")
        .unwrap();
    assert_eq!(status.code(), Some(143));
    assert_all_dead(&pids).await;
}
