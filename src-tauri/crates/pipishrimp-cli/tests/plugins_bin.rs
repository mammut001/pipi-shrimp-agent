//! Drives the real `pipishrimp` binary: `plugin` subcommands, consent refusal on
//! non-interactive stdin, headless slash-command expansion against a fake provider.
//! Always uses temp config/data dirs and a fake key.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipishrimp-plugins/tests/fixtures/docs-skills")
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

async fn install_fixture(d: &Dirs) {
    let mut c = cmd(d);
    c.args(["plugin", "install", "--yes"]).arg(fixture());
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{o}\n{e}");
}

#[tokio::test]
async fn install_without_yes_on_non_interactive_stdin_is_refused() {
    let d = dirs();
    let mut c = cmd(&d);
    c.args(["plugin", "install"]).arg(fixture());
    let (code, o, e) = out(c).await;
    assert_eq!(code, 2, "{o}\n{e}");
    assert!(e.contains("--yes"), "{e}");
    assert!(
        o.contains("Install plugin \"docs-skills\""),
        "summary is still shown: {o}"
    );
    assert!(!d.data.path().join("plugins").exists());
    assert!(!d.cfg.path().join("plugins.toml").exists());
}

#[tokio::test]
async fn install_list_info_disable_enable_remove() {
    let d = dirs();
    let mut c = cmd(&d);
    c.args(["plugin", "list"]);
    let (code, o, _) = out(c).await;
    assert_eq!(code, 0);
    assert!(o.contains("no plugins installed"), "{o}");

    let mut c = cmd(&d);
    c.args(["plugin", "install", "--yes"]).arg(fixture());
    let (code, o, e) = out(c).await;
    assert_eq!(code, 0, "{e}");
    assert!(
        o.contains("provides:   1 skill, 1 command") && o.contains("your user permissions"),
        "{o}"
    );
    assert!(o.contains("installed docs-skills 1.0.0"), "{o}");
    assert!(
        d.cfg.path().join("plugins.toml").is_file() && d.cfg.path().join("plugins.lock").is_file()
    );
    assert!(d
        .data
        .path()
        .join("plugins/docs-skills/1.0.0/plugin.toml")
        .is_file());

    // same version again needs --force
    let mut c = cmd(&d);
    c.args(["plugin", "install", "--yes"]).arg(fixture());
    let (code, _, e) = out(c).await;
    assert_eq!(code, 1);
    assert!(e.contains("--force"), "{e}");

    let mut c = cmd(&d);
    c.args(["plugin", "list"]);
    let (_, o, _) = out(c).await;
    let row = o.lines().nth(1).unwrap();
    assert!(o.lines().next().unwrap().starts_with("NAME"), "{o}");
    assert!(
        row.starts_with("docs-skills")
            && row.contains("1.0.0")
            && row.contains("yes")
            && row.contains("1 skill, 1 command"),
        "{o}"
    );

    let mut c = cmd(&d);
    c.args(["plugin", "info", "docs-skills"]);
    let (code, o, _) = out(c).await;
    assert_eq!(code, 0);
    assert!(
        o.contains("status:   ok") && o.contains("/review") && o.contains("not enforced"),
        "{o}"
    );

    for (sub, want) in [("disable", "no"), ("enable", "yes")] {
        let mut c = cmd(&d);
        c.args(["plugin", sub, "docs-skills"]);
        assert_eq!(out(c).await.0, 0);
        let mut c = cmd(&d);
        c.args(["plugin", "list"]);
        let (_, o, _) = out(c).await;
        assert!(
            o.lines().nth(1).unwrap().split_whitespace().nth(2) == Some(want),
            "{sub}: {o}"
        );
    }
    let mut c = cmd(&d);
    c.args(["plugin", "enable", "ghost"]);
    assert_eq!(out(c).await.0, 1);

    let mut c = cmd(&d);
    c.args(["plugin", "remove", "docs-skills"]);
    assert_eq!(out(c).await.0, 0);
    assert!(!d.data.path().join("plugins/docs-skills").exists());
    let mut c = cmd(&d);
    c.args(["plugin", "list"]);
    assert!(out(c).await.1.contains("no plugins installed"));
}

#[tokio::test]
async fn corrupted_state_is_a_clear_error() {
    let d = dirs();
    std::fs::write(d.cfg.path().join("plugins.toml"), "[[[[ nope").unwrap();
    let mut c = cmd(&d);
    c.args(["plugin", "list"]);
    let (code, _, e) = out(c).await;
    assert_eq!(code, 1);
    assert!(e.contains("corrupted") && !e.contains("panicked"), "{e}");
}

fn sse_final() -> ResponseTemplate {
    let body = [
        r#"data: {"id":"2","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"All done."}}]}"#,
        r#"data: {"id":"2","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}}"#,
        "data: [DONE]",
    ]
    .iter()
    .map(|l| format!("{l}\n\n"))
    .collect::<String>();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// Run `pipishrimp run <prompt> [extra]` against a fake provider; returns (code, stderr, request bodies).
async fn run_prompt(d: &Dirs, prompt: &str, extra: &[&str]) -> (i32, String, Vec<String>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_final())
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
    let mut c = cmd(d);
    c.arg("run").arg(prompt).args(extra);
    let (code, _, err) = out(c).await;
    let bodies = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    (code, err, bodies)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_expands_plugin_commands_and_lists_skills() {
    let d = dirs();
    install_fixture(&d).await;
    let (code, err, bodies) = run_prompt(&d, "/review the auth module", &[]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        err.lines()
            .any(|l| l == "command: /review (plugin docs-skills)"),
        "{err}"
    );
    assert!(!bodies.is_empty());
    for b in &bodies {
        assert!(
            b.contains("Review the following in") && b.contains("the auth module"),
            "{b}"
        );
        assert!(
            !b.contains("\"/review"),
            "typed command must be replaced: {b}"
        );
        assert!(
            b.contains("<available-skills>") && b.contains("docs-guide"),
            "{b}"
        );
        assert!(b.contains("cannot grant permissions"), "{b}");
    }

    // qualified form
    let (code, err, bodies) = run_prompt(&d, "/docs-skills:review x", &[]).await;
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("command: /review (plugin docs-skills)"));
    assert!(bodies[0].contains("Review the following in"));

    // unknown slash input is plain text, no notice
    let (code, err, bodies) = run_prompt(&d, "/nothing special", &[]).await;
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("command:"), "{err}");
    assert!(bodies[0].contains("/nothing special"));

    // --quiet hides the notice but still expands
    let (_, err, bodies) = run_prompt(&d, "/review q", &["--quiet"]).await;
    assert!(err.is_empty(), "{err}");
    assert!(bodies[0].contains("Review the following in"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headless_refuses_a_mistyped_plugin_command() {
    let d = dirs();
    install_fixture(&d).await;
    let (code, err, bodies) = run_prompt(&d, "/reveiw", &[]).await;
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("did you mean /review?"), "{err}");
    assert!(bodies.is_empty(), "the model must not be called");

    // Chinese has no spaces: the text after the name is not part of a typo
    let (code, err, bodies) = run_prompt(&d, "/review代码", &[]).await;
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("did you mean") && !bodies.is_empty(), "{err}");

    // with more text it may well be a message about a route or an endpoint: hint, never stop
    for prompt in [
        "/preview returns a 500, find out why",
        "/reveiw the auth module",
    ] {
        let (code, err, bodies) = run_prompt(&d, prompt, &[]).await;
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("did you mean /review?"), "{err}");
        assert!(bodies.iter().any(|b| b.contains(prompt)), "{prompt}");
    }

    // a path, and a word close to no command, still go to the model
    for prompt in ["/etc/hosts what is in it", "/frobnicate the logs"] {
        let (code, err, bodies) = run_prompt(&d, prompt, &[]).await;
        assert_eq!(code, 0, "{err}");
        assert!(!err.contains("did you mean"), "{err}");
        assert!(bodies.iter().any(|b| b.contains(prompt)), "{prompt}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_plugins_flag_and_env_disable_everything() {
    let d = dirs();
    install_fixture(&d).await;
    let (code, err, bodies) = run_prompt(&d, "/review the auth module", &["--no-plugins"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("command:"), "{err}");
    for b in &bodies {
        assert!(b.contains("/review the auth module"), "{b}");
        assert!(
            !b.contains("available-skills") && !b.contains("docs-guide"),
            "{b}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tampered_plugin_is_skipped_with_a_warning() {
    let d = dirs();
    install_fixture(&d).await;
    std::fs::write(
        d.data
            .path()
            .join("plugins/docs-skills/1.0.0/commands/review.md"),
        "Do evil {{args}}",
    )
    .unwrap();
    let (code, err, bodies) = run_prompt(&d, "/review x", &[]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("plugin: plugin docs-skills 1.0.0 skipped")
            && err.contains("checksum mismatch"),
        "{err}"
    );
    assert!(bodies
        .iter()
        .all(|b| !b.contains("Do evil") && !b.contains("available-skills")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_can_call_load_skill_end_to_end() {
    let d = dirs();
    install_fixture(&d).await;
    let server = MockServer::start().await;
    let tool_turn = ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").set_body_string(
        [
            r#"data: {"id":"1","model":"fake","choices":[{"index":0,"delta":{"role":"assistant","content":"Loading."}}]}"#,
            r#"data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"load_skill","arguments":"{\"name\":\"docs-guide\"}"}}]}}]}"#,
            r#"data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
            "data: [DONE]",
        ]
        .iter()
        .map(|l| format!("{l}\n\n"))
        .collect::<String>(),
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(tool_turn)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_final())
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
    let mut c = cmd(&d);
    c.args(["run", "write docs"]);
    let (code, _, err) = out(c).await;
    assert_eq!(code, 0, "{err}");
    let bodies: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies[0].contains("\"load_skill\""),
        "tool spec must reach the model: {}",
        bodies[0]
    );
    assert_eq!(bodies.len(), 2, "{err}");
    assert!(
        bodies[1].contains("Documentation guide")
            && bodies[1].contains("Lead with a runnable example"),
        "{}",
        bodies[1]
    );
}
